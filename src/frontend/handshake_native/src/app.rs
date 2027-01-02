//! Handshake native GUI shell (MT-002).
//! Opens the real wgpu window with a top title bar, bottom status bar (live backend /health), and
//! a central work-surface placeholder. Render logic lives in `ui()` (no eframe::Frame) so it is
//! driveable headlessly by egui_kittest.

mod calendar;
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
use handshake_app_state_settings::shortcut;
use handshake_app_state_rename::{Act, Kind, Target};
mod journal_editor;
mod layout_restore;
mod new_note;
mod note_reference_navigation;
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
mod sidebar;
mod collections;
mod tags;
mod wiki;

use handshake_backend_connection::Authorize as _;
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
use crate::stage_pane::{StageContent, StagePane};
use crate::tab_bar::{TabBar, TabBarColors, TabBarState, TabState, TAB_BAR_HEIGHT};
use crate::theme::{self, HsTheme};
use crate::top_menu_bar::{
    EditorMetaSegmentState, EditorSegmentAction, EditorStatusSegments, MenuBar, MenuBarAction,
    MenuBarState, MenuWindow,
};

use handshake_app_state_canvas::{Board, Created, Frame};
use handshake_backend_canvas::stage::Capture;

struct PreparedStageEmbed {
    in_flight_lease: crate::stage_pane::StageEmbedInFlightLease,
    launch_runtime: tokio::runtime::Handle,
    target: crate::stage_pane::EmbedTarget,
    target_epoch: u64,
    workspace_id: String,
    causal_action_id: Option<String>,
    fetch_result: Result<crate::interop::StageArtifactRef, crate::interop::StageInteropError>,
    canvas_inserted: bool,
    /// The card that this capture made, so that it can be taken away when its target is gone.
    canvas_created: Option<(Board, Created, Capture)>,
    event_emitter: Option<crate::event_emitter::NativeEditorEventEmitter>,
}

/// Exact immutable EventLedger receipt retained after the rich document has already saved. Every
/// failure replays this same event/event_id; none may re-run capture or insert another hsLink.
struct PendingStageLedgerEmission {
    _in_flight_lease: Option<crate::stage_pane::StageEmbedInFlightLease>,
    emitter: crate::event_emitter::NativeEditorEventEmitter,
    receipt: crate::event_emitter::NativeEditorEvent,
    artifact_id: String,
    sha256: String,
    target_pane: String,
    workspace_id: String,
    target_epoch: u64,
    last_error: Option<crate::event_emitter::EmitError>,
}

enum StageEmbedUiCompletion {
    Prepared(PreparedStageEmbed),
    Compensation {
        _in_flight_lease: crate::stage_pane::StageEmbedInFlightLease,
        target_pane: String,
        result: Result<(), String>,
    },
    Ledger {
        pending: PendingStageLedgerEmission,
        result: Result<crate::event_emitter::NativeEditorEvent, crate::event_emitter::EmitError>,
    },
    RouteLedger {
        receipt: crate::event_emitter::NativeEditorEvent,
        emitter: crate::event_emitter::NativeEditorEventEmitter,
        result: Result<crate::event_emitter::NativeEditorEvent, crate::event_emitter::EmitError>,
    },
}

type StageEmbedUiQueue = Arc<Mutex<Vec<StageEmbedUiCompletion>>>;

const STAGE_LEDGER_EMIT_ATTEMPTS: usize = 3;

fn stage_ledger_error_should_retry_same_emitter(error: &crate::event_emitter::EmitError) -> bool {
    matches!(
        error,
        crate::event_emitter::EmitError::Backpressure(_)
            | crate::event_emitter::EmitError::Transport(_)
            | crate::event_emitter::EmitError::PersistenceTimeout { .. }
    )
}

/// Once the hsLink save is canonical, EVERY emit failure retains the exact receipt and in-flight lease.
/// No error class is permission to mint a replacement receipt or run capture again. Errors tied to an
/// emitter generation (NoRuntime/WorkerClosed/WorkspaceMismatch) recover by rebinding on operator retry.
fn stage_ledger_error_requires_retention(_error: &crate::event_emitter::EmitError) -> bool {
    true
}

fn stage_ledger_pending_outcome(
    pending: &PendingStageLedgerEmission,
    error: impl Into<String>,
) -> crate::stage_pane::EmbedBackOutcome {
    crate::stage_pane::EmbedBackOutcome::LedgerPending {
        artifact_id: pending.artifact_id.clone(),
        sha256: pending.sha256.clone(),
        target_pane: pending.target_pane.clone(),
        event_id: pending.receipt.event_id.clone(),
        error: error.into(),
    }
}

/// Preserve a committed Stage route receipt outside the generic bounded frame queue until EventLedger
/// durably acknowledges that exact event. Queue admission alone never clears the slot, and the Stage
/// pane admits no later route while it is occupied.
fn dispatch_or_retain_stage_route_receipt(
    ctx: &egui::Context,
    stage: &Arc<Mutex<StagePane>>,
    queue: &StageEmbedUiQueue,
    runtime: Option<tokio::runtime::Handle>,
    receipt: crate::event_emitter::NativeEditorEvent,
) -> bool {
    let attempt = if let Ok(mut pane) = stage.lock() {
        pane.retain_route_receipt(receipt);
        pane.begin_route_receipt_attempt()
    } else {
        None
    };
    let Some(receipt) = attempt else {
        return false;
    };
    let Some(runtime) = runtime else {
        if let Ok(mut pane) = stage.lock() {
            pane.finish_route_receipt_attempt(&receipt.event_id, false);
        }
        return false;
    };
    let bus = crate::interop::InteractionBus::get_or_init(ctx);
    let emitter = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
        bus.event_emitter()
            .filter(|emitter| emitter.workspace_id() == receipt.workspace_id)
            .cloned()
    })
    .flatten();
    let Some(emitter) = emitter else {
        if let Ok(mut pane) = stage.lock() {
            pane.finish_route_receipt_attempt(&receipt.event_id, false);
        }
        return false;
    };
    let queue = Arc::clone(queue);
    let repaint = ctx.clone();
    runtime.spawn(async move {
        let result = emitter
            .emit_persisted(receipt.clone(), std::time::Duration::from_secs(10))
            .await;
        queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(StageEmbedUiCompletion::RouteLedger {
                receipt,
                emitter,
                result,
            });
        repaint.request_repaint();
    });
    true
}

fn apply_stage_route_ledger_completion(
    ctx: &egui::Context,
    stage: &Arc<Mutex<StagePane>>,
    receipt: crate::event_emitter::NativeEditorEvent,
    emitter: crate::event_emitter::NativeEditorEventEmitter,
    result: Result<crate::event_emitter::NativeEditorEvent, crate::event_emitter::EmitError>,
) -> Option<StageEmbedUiCompletion> {
    let persisted = matches!(
        result.as_ref(),
        Ok(acknowledged) if acknowledged.event_id == receipt.event_id
    );
    if persisted {
        let acknowledged = result
            .as_ref()
            .expect("persisted Stage route result was matched above");
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let callback_dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.surface_registry()
                .dispatch_event_emitted(acknowledged, &emitter);
        })
        .is_some();
        if !callback_dispatched {
            return Some(StageEmbedUiCompletion::RouteLedger {
                receipt,
                emitter,
                result,
            });
        }
    }
    if let Ok(mut pane) = stage.lock() {
        pane.finish_route_receipt_attempt(&receipt.event_id, persisted);
    }
    None
}

/// Move a retained post-save receipt onto the currently installed emitter only when that emitter is
/// live for the receipt's immutable workspace. The event itself is never rewritten.
fn rebind_stage_ledger_emitter_from_bus(
    ctx: &egui::Context,
    pending: &mut PendingStageLedgerEmission,
) -> bool {
    let bus = crate::interop::InteractionBus::get_or_init(ctx);
    let live = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
        bus.event_emitter()
            .filter(|emitter| emitter.workspace_id() == pending.workspace_id)
            .cloned()
    })
    .flatten();
    if let Some(emitter) = live {
        pending.emitter = emitter;
        true
    } else {
        false
    }
}

/// Run a bounded same-identity persistence retry off the frame thread. `pending.receipt` is cloned for
/// each attempt, preserving every payload field and the event_id. The completion always returns through
/// the UI queue; this task never mutates Stage/editor state.
async fn emit_stage_ledger_with_retry(
    pending: &PendingStageLedgerEmission,
    timeout: std::time::Duration,
    max_attempts: usize,
) -> Result<crate::event_emitter::NativeEditorEvent, crate::event_emitter::EmitError> {
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let result = pending
            .emitter
            .emit_persisted(pending.receipt.clone(), timeout)
            .await;
        let retry = result
            .as_ref()
            .err()
            .is_some_and(stage_ledger_error_should_retry_same_emitter)
            && attempt < max_attempts.max(1);
        if !retry {
            return result;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150 * attempt as u64)).await;
    }
}

fn spawn_stage_ledger_emit(
    runtime: tokio::runtime::Handle,
    queue: StageEmbedUiQueue,
    repaint: egui::Context,
    pending: PendingStageLedgerEmission,
) {
    runtime.spawn(async move {
        let result = emit_stage_ledger_with_retry(
            &pending,
            std::time::Duration::from_secs(10),
            STAGE_LEDGER_EMIT_ATTEMPTS,
        )
        .await;
        let mut queue = queue.lock().unwrap_or_else(|error| error.into_inner());
        queue.push(StageEmbedUiCompletion::Ledger { pending, result });
        drop(queue);
        repaint.request_repaint();
    });
}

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

/// The content-presentation mode the shell is in (MT-015 VIEW menu). Mirrors the React workspace
/// `viewMode` (`NSFW`/`SFW`): NSFW shows adult content surfaces, SFW hides them. The native shell
/// owns the flag (MT-015 toggles it from the VIEW menu); the surfaces that consume it land in later
/// MTs, so this is an in-memory flag in MT-015 (not yet persisted), mirroring how MT-003 introduced
/// the theme flag before the settings-persistence MT wired it to the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    /// Adult content surfaces shown (the production default).
    Nsfw,
    /// Adult content surfaces hidden.
    Sfw,
}

impl ViewMode {
    /// The other mode (the VIEW > View Mode menu toggles between the two).
    pub fn toggled(self) -> Self {
        match self {
            ViewMode::Nsfw => ViewMode::Sfw,
            ViewMode::Sfw => ViewMode::Nsfw,
        }
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingTabCloseTarget {
    pane_id: PaneId,
    pane_type: PaneType,
    content_id: Option<String>,
}

/// WP-KERNEL-012 MT-008 REMEDIATION: the typed LSP attach state the shell keeps for the mounted code
/// pane. The HONEST absent-state is a first-class variant — when no language server exists on the host
/// PATH the shell records (and a test/agent can read) exactly WHAT was probed and that nothing was
/// attached, rather than pretending an LSP is live (never fake).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspAttachState {
    /// No runtime handle has arrived yet, so discovery/attach has not run.
    NotProbed,
    /// A language server was discovered and installed, but lazy `didOpen` has not completed a live
    /// initialize handshake yet.
    Configured {
        command: String,
        language_id: String,
    },
    /// The first lazy `didOpen` is currently spawning/initializing the configured server.
    Initializing {
        command: String,
        language_id: String,
    },
    /// The configured server has a live stdout transport after initialize.
    Attached {
        command: String,
        language_id: String,
    },
    /// A previously attempted/attached transport is down and the bounded host retry loop is waiting or
    /// issuing a fresh `didOpen`.
    Restarting {
        command: String,
        language_id: String,
    },
    /// No language server exists on the host PATH for the mounted document's language — the typed
    /// absent-state (the panel keeps its graceful disabled client; every LSP method degrades to empty).
    Absent {
        language_id: String,
        probed_command: String,
    },
}

/// Stable AccessKit target for the operator-visible code-language-server health segment.
pub const CODE_EDITOR_LSP_STATUS_AUTHOR_ID: &str = "code-editor.lsp-status";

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
    /// Revision key + typed projection cache for the shared global-Find bridge. MT-029 can return a
    /// paginated workspace-sized result set, so raw rows are projected only when its revision changes.
    shared_find_projection_key: Option<(u64, u64, String, bool)>,
    shared_find_code_entries: Vec<crate::interop::SharedCodeFindEntry>,
    shared_find_note_entries: Vec<crate::interop::SharedNoteFindEntry>,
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
    pending_tab_close_batch: VecDeque<PendingTabCloseTarget>,
    /// WP-KERNEL-012 MT-079: the last code-editor host-routed command the shell drained
    /// (`Save`/`OpenCommandPalette` — Undo/Redo dispatch directly to the bus). Exposed via
    /// [`last_editor_command`](Self::last_editor_command) so the dispatch is perceivable + testable (the
    /// Save WRITE itself is a typed carry owned by the document shell). `None` until one is dispatched.
    last_editor_command: Option<CodeEditorAction>,
    /// Commands drained during a source-scoped post-popout pass but belonging to another pane are
    /// retained for the next full host drain; source scoping must never destroy them.
    deferred_code_commands: VecDeque<CodeEditorHostCommand>,
    /// WP-KERNEL-012 MT-008 REMEDIATION: the typed LSP attach state for the mounted code pane.
    /// `NotProbed` until a runtime handle arrives (discovery needs nothing, but attach is pointless
    /// without a runtime to drive the async client); then either `Attached` (a real language server
    /// was discovered on PATH and installed via `set_lsp_client`) or the HONEST typed `Absent` state
    /// (no server on this host — the editor stays on the graceful disabled path, never a fake).
    lsp_attach: LspAttachState,
    /// Independent attach/restart state per detected language. Detached documents must keep syncing
    /// even when the globally active pane belongs to a different language.
    lsp_attach_by_language: HashMap<String, LspAttachState>,
    /// WP-KERNEL-012 MT-008 REMEDIATION: the `(uri, buffer_version)` last pushed to the LSP server by
    /// the host drive loop. `None` until the first `didOpen`. A uri change re-opens (didOpen); a
    /// buffer_version bump on the same uri pushes a full-text `didChange`.
    lsp_doc_sync: HashMap<String, (String, u64)>,
    /// Earliest instant at which a failed/dead LSP may be restarted. Prevents a missing/crashing server
    /// from spawning once per frame while still recovering automatically.
    lsp_retry_not_before_by_language: HashMap<String, std::time::Instant>,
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
    /// The content-presentation mode (MT-015 VIEW menu). In-memory in MT-015 (the consuming surfaces +
    /// persistence land in later MTs). Defaults to NSFW (the production default).
    view_mode: ViewMode,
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
    engine_profiles: crate::settings_dialog::EngineProfilesSettingsState,
    engine_profiles_response: Option<PendingEngineProfileResponse>,
    operator_chat_inventory_refresh: Option<crate::operator_chat_pane::EngineProfileInventoryRefresh>,
    /// The line "2 things wait for you" at the top and the tab "Jobs".
    waiting_items: crate::waiting_items::WaitingItems,
    swarm_model_sessions: crate::settings_dialog::SwarmModelSessionsSettingsState,
    swarm_concurrency_epoch: u64,
    swarm_concurrency_pending: Option<(u64, String, Arc<crate::local_account::AuthenticatedContext>, crate::backend_client::SwarmConcurrencyCell)>,
    swarm_concurrency_refresh_pending: bool,
    swarm_concurrency_poll_after: Option<std::time::Instant>,
    cloud_models: crate::settings_dialog::CloudModelsSettingsState,
    cloud_access_client: Option<crate::backend_client::CloudAccessClient>,
    cloud_access_cell: crate::backend_client::CloudAccessCell,
    cloud_access_refresh_pending: bool,
    cloud_refresh_in_flight: Arc<std::sync::atomic::AtomicBool>,
    cloud_epoch: u64,
    cloud_panel_generation: u64,
    cloud_host_generation: u64,
    cloud_cli_start_in_flight: bool,
    cloud_uncertain_login_owners: Vec<(u64, u64, String, Option<String>)>,
    cloud_login_cancel_pending: Option<(u64, String)>,
    cloud_revisions: HashMap<String, u64>,
    cli_login_poll_in_flight: Arc<std::sync::atomic::AtomicBool>,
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
    last_editor_memory_context: Option<(PaneId, crate::fems::memory_client::MemoryContext)>,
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
    /// MT-023 bottom drawer stash shelf (C6): the collapsible panel ABOVE the MT-022 rail with the four
    /// typed cards (Agenda/Mail/Lists/Notes). Owns the resizable height + per-card live data; the app
    /// owns the persisted open flag ([`bottom_drawer_open`](Self::bottom_drawer_open), MT-014
    /// `drawers.bottom`) and the off-thread fetch wiring below.
    drawer: crate::stash_shelf::DrawerStashShelf,
    /// MT-023 off-thread client for the drawer card data (verified `/loom/views/all` view-count +
    /// `/loom/journals/{today}` daily-journal endpoints — the contract's `table`/`calendar`/`total` were
    /// STALE). `None` in the no-runtime test shell (the cards then show their pre-fetch state and never do
    /// I/O).
    drawer_data_client: Option<crate::backend_client::DrawerDataClient>,
    /// The async cell the spawned drawer fetches write `(kind, Ok/Err)` into; drained (try_lock) each
    /// frame and folded into the matching card (HBR-QUIET — the network ran off the UI thread). One slot:
    /// the three fetches deliver sequentially and the UI drains between frames, so a single cell suffices.
    drawer_data_cell: crate::backend_client::DrawerDataCell,
    /// Set true when the drawer opens so the one-shot card fetches fire ONCE on open (not per frame —
    /// RISK-023-C). Cleared after the fetches are dispatched.
    drawer_fetch_pending: bool,
    /// The drawer open flag as of the last frame, so [`drive_drawer`](Self::drive_drawer) detects the
    /// closed→open transition and fires the one-shot fetches exactly once per open (no matter which
    /// surface toggled `bottom_drawer_open`: the affordance, the left-rail stash button, or the palette).
    drawer_prev_open: bool,
    /// MT-024 off-thread client for the drawer CARD ACTION backend mutations (pin/discard/stow/
    /// attach-evidence — all VERIFIED endpoints). `None` without a runtime. Genuinely CONSUMED by
    /// [`apply_drawer_action`](Self::apply_drawer_action).
    drawer_action_client: Option<crate::backend_client::DrawerActionClient>,
    /// The cell the spawned drawer-action tasks write `Ok(())`/`Err(msg)` into; drained each frame into
    /// [`drawer_action_error`](Self::drawer_action_error) (the SCM/canvas receipt-cell pattern).
    drawer_action_cell: crate::backend_client::DrawerActionCell,
    /// The last drawer-action error (drained from `drawer_action_cell`), surfaced on the drawer; `None`
    /// when the last action succeeded or none has run. Readable out-of-process via the drawer debug state.
    drawer_action_error: Option<String>,
    /// MT-024: pending typed promote / send-to-pane intents a swarm reader can observe + the UI applies
    /// (the LOCAL, no-backend actions). Wrapped in `Arc<Mutex<..>>` so a swarm agent reader does not race
    /// the UI writer (HBR-SWARM). The most recent intent of each kind is retained until consumed.
    drawer_intents: std::sync::Arc<std::sync::Mutex<DrawerIntents>>,
    /// MT-024: the active job id (if any) an Attach-evidence action records the block against. `None` when
    /// no job is active — Attach-evidence then shows a tooltip and makes NO backend call (AC-024-9).
    active_job_id: Option<String>,
    /// MT-024 BLOCKER FIX (HBR-STOP / RISK-024-A / AC-024-11 / CONTROL-024-A): the ARMED confirm-discard
    /// state — the card kind plus its backend target. Selecting Discard does NOT dispatch the DELETE; it
    /// sets this to `Some((kind, target))`, which makes [`drive_drawer`](Self::drive_drawer) render the
    /// in-app "Confirm Discard" `egui::Window` (HBR-QUIET — never an OS dialog). The DELETE fires ONLY when
    /// the window's OK is pressed; Cancel clears this with NO backend call. `None` when no discard is
    /// awaiting confirmation.
    confirm_discard: Option<(
        crate::stash_shelf::DrawerCardKind,
        crate::stash_shelf::DrawerActionTarget,
    )>,
    /// MT-024 MAJOR FIX (AC-024-4/5): the kind of the card whose last action SUCCEEDED, retained so the
    /// drawer shows a brief success indicator (the contract's card-removal/reorder lifecycle assumes a
    /// per-block item list; the MT-023 TYPE-card drawer's success effect is feedback + count refresh, not
    /// removal/reorder — disclosed deviation). `None` when the last action failed or none has run.
    drawer_action_success: Option<crate::stash_shelf::DrawerCardKind>,
    /// MT-024 MAJOR FIX (AC-024-4/5): the card kind whose persisting action is in flight, set at dispatch
    /// so the receipt drain can attribute the success/failure to the right card (the `DrawerActionCell`
    /// carries only `Result<(), String>`). Actions deliver sequentially and the UI drains between frames,
    /// so the most-recent in-flight kind is the one the next receipt belongs to. `None` between actions.
    drawer_action_in_flight: Option<crate::stash_shelf::DrawerCardKind>,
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
    /// MT-033: whether the Stage pane (bottom panel) is shown. Starts closed; the shell drain OPENS it the
    /// frame content is routed in (so "Route to Stage" is observable, not a silent no-op). A future
    /// affordance / pane-close action can flip it back.
    stage_panel_open: bool,
    /// WP-KERNEL-012 MT-066 REMEDIATION (operator reopen item 4 — the embed-back leg is now LIVE):
    /// OPTIONAL test override for the Stage embed-back read client base URL. `None` in production, so the
    /// `drive_secondary_mounts` embed-back drain builds `StageClient::production()` (the config-resolved
    /// [`crate::backend_client::BACKEND_BASE_URL`] + the shared reqwest pool — the exact surface
    /// `stage_interop` documents). A test points this at a mock server so the LIVE off-thread embed-back
    /// fetch resolves deterministically (e.g. a 404 => the honest `EmbedBackEndpointAbsent` typed blocker)
    /// without a real backend.
    stage_embed_back_base_url: Option<String>,
    /// Exact editor target captured before Stage takes focus. Opening the dock replaces the active tab,
    /// so resolving the target later would misclassify a Canvas origin as a note.
    stage_embed_target: Option<crate::stage_pane::EmbedTarget>,
    /// Invalidates an off-thread embed when its retained pane/tab/board target changes before mutation.
    stage_embed_target_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// WP-KERNEL-012 MT-066 REMEDIATION: guards the off-thread Stage embed-back read so a repeated
    /// "Embed Stage Capture" press cannot stack duplicate in-flight probes; cleared when the read resolves.
    stage_embed_back_in_flight: Arc<std::sync::atomic::AtomicBool>,
    /// Off-thread Stage IO publishes here; only the UI-authority drain may revalidate the retained
    /// target and mutate rich/Stage state.
    stage_embed_ui_queue: StageEmbedUiQueue,
    /// A document-saved Stage receipt whose persistence result remained ambiguous after bounded retries.
    /// The Stage action consumes this exact value before it is allowed to start another capture.
    stage_embed_ledger_retry: Option<PendingStageLedgerEmission>,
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

/// MT-024 LOCAL drawer-action intents (no backend): the most recent Promote / SendToPane signal a swarm
/// reader observes and the host applies. Concurrency-safe (HBR-SWARM): held behind an `Arc<Mutex<..>>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrawerIntents {
    /// `Some(block_id)` when a Promote action asked to promote a stashed block into the active pane.
    pub promote_block_id: Option<String>,
    /// `Some((block_id, pane_id))` when a Send-to-pane action asked to route a block to a pane.
    pub send_to_pane: Option<(String, String)>,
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
    relevant_memory: Arc<Mutex<crate::fems::relevant_memory_panel::RelevantMemoryPanel>>,
    relevant_memory_nav: Arc<Mutex<Vec<crate::fems::relevant_memory_panel::MemoryNavTarget>>>,
    /// The Stage pane state + the embed-back request flag.
    stage: Arc<Mutex<crate::stage_pane::StagePane>>,
    stage_embed_requested: Arc<std::sync::atomic::AtomicBool>,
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
    fr_pane: Arc<Mutex<crate::flight_recorder_pane::FlightRecorderPane>>,
    fr_fetch: crate::editor_pane_factories::FlightRecorderFetchCell,
    fr_load_requested: Arc<std::sync::atomic::AtomicBool>,
    fr_fetch_started: std::sync::atomic::AtomicBool,
    fr_delivered: std::sync::atomic::AtomicBool,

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
        DailyJournalPaneMount, DiffMergePaneMount, FlightRecorderPaneMount, FolderTreePaneMount,
        GraphViewPaneMount, ManualPaneMount, OutgoingLinksPaneMount, OutlinePaneMount,
        RelevantMemoryPaneMount, SidebarPaneMount, StagePaneMount, TagsPaneMount,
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
    let relevant_memory = Arc::new(Mutex::new(
        crate::fems::relevant_memory_panel::RelevantMemoryPanel::new(),
    ));
    let relevant_memory_nav = Arc::new(Mutex::new(Vec::new()));
    map.insert(
        PaneType::Placeholder("Relevant Memory".to_owned()),
        Box::new(RelevantMemoryPaneMount::new(
            Arc::clone(&relevant_memory),
            Arc::clone(&palette),
            Arc::clone(&relevant_memory_nav),
        )),
    );

    // ── Stage pane (PaneType::Placeholder("Stage")) ──────────────────────────────────────────────────
    let stage = Arc::new(Mutex::new(crate::stage_pane::StagePane::new()));
    let stage_embed_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    map.insert(
        PaneType::Placeholder("Stage".to_owned()),
        Box::new(StagePaneMount::new(
            Arc::clone(&stage),
            Arc::clone(&palette),
            Arc::clone(&stage_embed_requested),
        )),
    );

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
    let fr_fetch = crate::editor_pane_factories::FlightRecorderFetchCell::new();
    let fr_pane = Arc::new(Mutex::new(
        crate::flight_recorder_pane::FlightRecorderPane::new(
            std::sync::Arc::new(fr_fetch.clone()),
            crate::event_emitter::ErrorRing::new(),
        ),
    ));
    let fr_load_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    map.insert(
        PaneType::FlightRecorder,
        Box::new(FlightRecorderPaneMount::new(
            Arc::clone(&fr_pane),
            Arc::clone(&palette),
            Arc::clone(&fr_load_requested),
        )),
    );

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
        relevant_memory_nav,
        stage,
        stage_embed_requested,
        calendar,
        manual_state,
        tags,
        sidebar,
        collection,
        outline_panel,
        wiki,
        folders,
        diff_slot,
        fr_pane,
        fr_fetch,
        fr_load_requested,
        fr_fetch_started: std::sync::atomic::AtomicBool::new(false),
        fr_delivered: std::sync::atomic::AtomicBool::new(false),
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
        app.attach_lsp_for_mounted_code_pane();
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
            shared_find_projection_key: None,
            shared_find_code_entries: Vec::new(),
            shared_find_note_entries: Vec::new(),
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
            lsp_attach: LspAttachState::NotProbed,
            lsp_attach_by_language: HashMap::new(),
            lsp_doc_sync: HashMap::new(),
            lsp_retry_not_before_by_language: HashMap::new(),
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
            view_mode: ViewMode::Nsfw,
            command_palette_open: false,
            command_palette_open_count: 0,
            quick_switcher: Default::default(),
            quick_switcher_nav_status: None,
            nav_pending_label: None,
            pending_backlink_open_retry: VecDeque::new(),
            settings_open: false,
            engine_profiles: crate::settings_dialog::EngineProfilesSettingsState::default(),
            engine_profiles_response: None,
            operator_chat_inventory_refresh: None,
            waiting_items: crate::waiting_items::WaitingItems::default(),
            swarm_model_sessions: crate::settings_dialog::SwarmModelSessionsSettingsState::default(),
            swarm_concurrency_epoch: 0,
            swarm_concurrency_pending: None,
            swarm_concurrency_refresh_pending: false,
            swarm_concurrency_poll_after: None,
            cloud_models: crate::settings_dialog::CloudModelsSettingsState::default(),
            cloud_access_client: Some(crate::backend_client::CloudAccessClient::production()),
            cloud_access_cell: Arc::new(Mutex::new(Vec::new())),
            cloud_access_refresh_pending: false,
            cloud_refresh_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cloud_epoch: 0,
            cloud_panel_generation: 0,
            cloud_host_generation: 0,
            cloud_cli_start_in_flight: false,
            cloud_uncertain_login_owners: Vec::new(),
            cloud_login_cancel_pending: None,
            cloud_revisions: HashMap::new(),
            cli_login_poll_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
            // MT-023: the bottom drawer + its off-thread card-data client bridged onto the app runtime
            // (the MT-009 off-thread pattern). The drawer is collapsed by default (only the affordance
            // shows); the fetches fire when it opens.
            drawer: crate::stash_shelf::DrawerStashShelf::new(),
            drawer_data_client: Some(crate::backend_client::DrawerDataClient::production(
                rt_handle.clone(),
            )),
            drawer_data_cell: Arc::new(Mutex::new(None)),
            drawer_fetch_pending: false,
            drawer_prev_open: false,
            // MT-024: the card-action client bridged onto the app runtime (same pattern as the
            // SCM/canvas/loom-block clients). Genuinely consumed by apply_drawer_action.
            drawer_action_client: Some(crate::backend_client::DrawerActionClient::production(
                rt_handle.clone(),
            )),
            drawer_action_cell: Arc::new(Mutex::new(None)),
            drawer_action_error: None,
            drawer_intents: Arc::new(Mutex::new(DrawerIntents::default())),
            active_job_id: None,
            confirm_discard: None,
            drawer_action_success: None,
            drawer_action_in_flight: None,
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
            stage_panel_open: false,
            stage_embed_back_base_url: None,
            stage_embed_target: None,
            stage_embed_target_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            stage_embed_back_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stage_embed_ui_queue: Arc::new(Mutex::new(Vec::new())),
            stage_embed_ledger_retry: None,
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

    fn shutdown_mcp_server(&mut self) {
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
            &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
        self.mcp_action_channel.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancel_pending_actions();
        let Some(mut server) = self.mcp_server.take() else {
            return;
        };
        self.mcp_window_registry().release_live_root();
        crate::mcp::startup::shutdown_server(&mut server);
    }


    /// Resolve the viewport the MCP snapshot capture pass must lay out against (WP-KERNEL-012 MT-121).
    ///
    /// The capture pass renders on an ISOLATED `egui::Context`, so it does not inherit the live
    /// window's size. Left unset, `RawInput::screen_rect` is `None` and egui substitutes a synthetic
    /// 10000x10000 viewport (`egui-0.33.3/src/input_state/mod.rs:368`) — every bound the snapshot then
    /// publishes to a model describes a window that does not exist. This resolver is the single place
    /// that decides the capture viewport, and it never returns egui's unsized default:
    ///
    /// 1. The live frame context's own viewport, when the shell has rendered at least one frame. These
    ///    coordinates are directly comparable to the pixels the operator (and `argus.screenshot`) sees.
    /// 2. Otherwise the shell's declared default window size ([`SNAPSHOT_FALLBACK_VIEWPORT`], the same
    ///    `with_inner_size` the real window opens at in `main.rs`), reported as
    ///    [`crate::accessibility::ViewportSource::DeclaredFallback`] so a reader can tell the geometry
    ///    was not measured against a live window.
    ///
    /// The live value is also REJECTED when it is non-finite, degenerate, or is itself egui's unsized
    /// default — a live context that never received a `screen_rect` (a bare `Context::default()` held
    /// by a headless caller) must not launder the 10000x10000 rect into the published contract.
    fn snapshot_viewport(&self) -> (egui::Rect, crate::accessibility::SnapshotViewport) {
        let declare = |rect: egui::Rect, source: crate::accessibility::ViewportSource| {
            (
                rect,
                crate::accessibility::SnapshotViewport {
                    x: rect.min.x,
                    y: rect.min.y,
                    w: rect.width(),
                    h: rect.height(),
                    source,
                },
            )
        };
        if let Some(live_ctx) = self.frame_ctx.as_ref() {
            let live = live_ctx.input(|i| i.viewport_rect());
            let usable = live.is_finite()
                && live.width() >= MIN_SNAPSHOT_VIEWPORT_SIDE
                && live.height() >= MIN_SNAPSHOT_VIEWPORT_SIDE
                && !is_egui_unsized_viewport(live);
            if usable {
                return declare(live, crate::accessibility::ViewportSource::LiveWindow);
            }
        }
        declare(
            egui::Rect::from_min_size(egui::Pos2::ZERO, SNAPSHOT_FALLBACK_VIEWPORT),
            crate::accessibility::ViewportSource::DeclaredFallback,
        )
    }

    /// Capture the live UI tree into the shared MCP snapshot slot. Runs `ui()` once on a fresh
    /// AccessKit-enabled context with `capturing_snapshot` set, so the async pollers / event drains /
    /// layout scheduler are skipped (no double side effects); the resulting `accesskit::TreeUpdate` is
    /// projected to a [`UiTreeSnapshot`] (the MT-026 path) and stored for the MCP `list_widgets` tool.
    ///
    /// MT-121: the capture pass is given an explicit `screen_rect` from [`Self::snapshot_viewport`], and
    /// that viewport is published on the snapshot, so the bounds a model reads through `argus.inspect`
    /// are viewport-relative to a REAL window rather than to egui's unsized 10000x10000 default.
    ///
    /// MT-135: the fresh context also starts with an EMPTY [`egui::Memory`], which is where popup
    /// open state lives — so an open context menu was visible on screen and absent from the published
    /// snapshot. [`crate::accessibility::project_open_popup`] carries the live context's single
    /// open-popup entry across, which covers every memory-backed popup surface through one mechanism.
    fn refresh_mcp_snapshot(&mut self) {
        self.refresh_mcp_snapshot_with_production_context(None);
    }

    fn refresh_mcp_snapshot_with_production_context(&mut self, production_ctx: Option<&egui::Context>) {
        let answered = self.mcp_window_registry().begin_snapshot_pass();
        if self.workspaces.editor.is_some() {
            self.mcp_window_registry().finish_snapshot_pass(answered);
            return;
        }
        let (viewport_rect, declared_viewport) = self.snapshot_viewport();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        // MT-121 (FAIL_V4 B2): when the pass is laid out against the LIVE window, also project that
        // window's layout memory - egui's persistable widget state from `Memory::data` (panel rects,
        // scroll offsets, collapsing/resize/text-edit state), rebuilt from its serialized form, and
        // `Memory::areas()` (remembered and anchored Area geometry) - plus its zoom factor, native
        // pixels_per_point and input clock. Temporary `Memory::data` entries, where the shell keeps
        // its live shared handles (InteractionBus, divider-witness buffer, frame error ring), are
        // never copied (FAIL_V5 B1). Without them the pass laid out
        // memory-positioned surfaces as if shown for the first time (the bottom-right stash
        // affordance 541pt and the Handpick header 9pt from where they render) on a 1.0 pixel grid.
        // A declared-fallback pass keeps a fresh memory: live layout state measured against a
        // rejected viewport would not describe the declared one. Focus, interaction and the
        // open-popup slot stay behind; see `accessibility::layout_projection`.
        let layout_source = self.frame_ctx.as_ref().filter(|_| {
            declared_viewport.source == crate::accessibility::ViewportSource::LiveWindow
        });
        if let Some(live_ctx) = layout_source {
            crate::accessibility::project_live_layout_memory(live_ctx, &ctx);
            // The first production update runs inside a pass, before its counter advances.
            // A headless context may have a viewport but no fonts before its first pass.
            if production_ctx == Some(live_ctx) || live_ctx.cumulative_pass_nr() > 0 {
                let definitions = live_ctx.fonts(|fonts| fonts.definitions().clone());
                ctx.set_fonts(definitions);
            }
        }
        // MT-121: `RawInput::default()` leaves `screen_rect: None`, which makes egui lay the whole
        // capture pass out in a synthetic 10000x10000 viewport. Declare the real one instead, with the
        // live viewport's native pixels_per_point and input clock when the pass is a live one.
        let raw_input = crate::accessibility::capture_raw_input(layout_source, viewport_rect);
        // Snapshot capture renders on an isolated egui context to avoid replaying live-frame side
        // effects. Carry the live per-document Reading-mode store into that context so Argus observes
        // the same editor mode the operator sees. Without this projection a live Reading view was
        // re-rendered as Edit for MCP inspection, including Edit-only authority warnings and controls,
        // which made the accessibility snapshot contradict the visible application state.
        if let Some(live_ctx) = self.frame_ctx.as_ref() {
            let reading_modes = crate::rich_editor::reading_mode::reading_mode_store(live_ctx);
            crate::rich_editor::reading_mode::write_reading_mode_store(&ctx, &reading_modes);
            // MT-135: carry the live context's OPEN POPUP into the capture context. egui keeps at
            // most one open popup per viewport, so this single call projects EVERY memory-backed
            // popup surface - top menu-bar dropdowns, pane/tab/tree/editor context menus, and any
            // future `egui::Popup` caller - without a per-menu allowlist and without a registration
            // step when a new menu is added. Only the popup id and its stored anchor position
            // cross the context boundary: focus, scroll, and the rest of `egui::Memory` stay behind
            // so the capture pass lays out exactly like the live frame and the MT-121 coordinate
            // contract still holds. See `accessibility::popup_projection` for the full rationale.
            crate::accessibility::project_open_popup(live_ctx, &ctx);
        }
        // The tracked top menu is a FORWARD projection, not a second visibility allowlist: a
        // model-dispatched menu open sets `mcp_open_top_menu` before the live context has rendered
        // that popup, so there is nothing for the memory projection above to discover yet. When the
        // live context HAS rendered it, both paths name the same popup id and the write is
        // idempotent.
        if let Some(menu) = self.mcp_open_top_menu {
            crate::top_menu_bar::set_menu_popup_open(&ctx, menu, true);
        }
        if let Ok(mut board) = self.editor_mounts.secondary.canvas.view.lock() {
            board.set_snapshot_capture_mode(true);
        }
        if let Ok(mut graph) = self.editor_mounts.secondary.graph.view.lock() {
            graph.set_snapshot_capture_mode(true);
        }
        self.active_mounted_code_panel()
            .set_snapshot_capture_mode(true);
        self.capturing_snapshot = true;
        crate::accessibility::mark_capture_context(&ctx);
        let output = ctx.run(raw_input, |ctx| self.ui(ctx));
        self.capturing_snapshot = false;
        if let Ok(mut board) = self.editor_mounts.secondary.canvas.view.lock() {
            board.set_snapshot_capture_mode(false);
        }
        if let Ok(mut graph) = self.editor_mounts.secondary.graph.view.lock() {
            graph.set_snapshot_capture_mode(false);
        }
        self.active_mounted_code_panel()
            .set_snapshot_capture_mode(false);
        if let Some(update) = output.platform_output.accesskit_update {
            let mut snapshot = crate::accessibility::collect_ui_tree_snapshot_with_viewport(
                &update,
                Some(declared_viewport),
            );
            let original_children = snapshot.root.children.len();
            self.project_stage_action(&mut snapshot);
            self.project_cross_reference(&mut snapshot);
            self.project_unified_undo(&mut snapshot);
            self.project_flight_recorder_open(&mut snapshot);
            self.project_quick_switcher_open(&mut snapshot);
            self.project_quick_switcher_search(&mut snapshot);
            self.project_ckc_module(&mut snapshot);
            self.project_graph_open(&mut snapshot);
            self.project_sidebar_pin_removal(&mut snapshot);
            self.project_fems_proposal_flow(&mut snapshot);
            self.project_loom_search_open(&mut snapshot);
            self.project_find_result_open(&mut snapshot);
            self.project_locus_ref_open(&mut snapshot);
            // MT-117 owns only the four Stage/rich-save/Calendar targets no earlier observer claims,
            // so it can never overwrite another mechanism's declaration.
            self.project_interop_action(&mut snapshot);
            self.project_host_mount(&mut snapshot);
            // MT-065 V5 projects LAST: it owns only the four FEMS swarm-flow targets no earlier
            // observer claims, so publishing it last keeps its declarations from being overwritten
            // without ever overwriting another mechanism's declaration.
            self.project_fems_swarm_flow(&mut snapshot);
            // Publish the post-render tree and release its ActionChannel transactions as one ordered
            // handoff. Mutation dispatch takes these locks snapshot -> channel; retaining that order
            // here prevents a waiter from observing "target free" and cloning the pre-render tree in
            // the gap before publication.
            let windows = self
                .mcp_windows
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let duplicates = semantic_snapshot::presented_duplicates(
                &update,
                &snapshot.root.children[original_children..],
            );
            windows
                .divider_witness
                .report_duplicate_author_ids(crate::mcp::argus::MAIN_WINDOW_ID, &duplicates);
            let mut slot = self
                .mcp_snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut channel = self
                .mcp_action_channel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // The capture time alone is no change. An action that finishes is one, even without a trace
            // in the tree: its receipt names the revision before and after it.
            let changed = channel.publish_duplicate_ids(duplicates)
                || channel.pending() > 0
                || slot.root != snapshot.root
                || slot.viewport != snapshot.viewport;
            channel.acknowledge_after_live_render(&snapshot, production_ctx);
            *slot = snapshot;
            windows.note_root_snapshot_locked(production_ctx, changed);
            windows.finish_snapshot_pass(answered);
            drop(channel);
            drop(slot);
            self.release_finished_actions();
        }
    }

    /// Runs after the snapshot that shows a finished action, and after a frame in which no model
    /// client waits for one: the operator's own actions must be released as well.
    fn release_finished_actions(&mut self) {
        // A failed Retry uses a transient target. Keep it absent until the exact projected tree
        // has terminalized the receipt and been published, then permit a later fresh snapshot to
        // discover a new Retry declaration.
        if let Ok(pane) = self.editor_mounts.secondary.fr_pane.lock() {
            pane.acknowledge_action_terminal_snapshot();
        }
        // Canvas viewport/removal declarations include action-specific prior/requested state.
        // Retain that semantic through the terminal snapshot above, then rearm so the next inspect
        // of the same control cannot inherit stale action context.
        if let Ok(mut board) = self.editor_mounts.secondary.canvas.view.lock() {
            board.acknowledge_action_terminal_snapshot();
        }
    }

    /// The shared MCP action channel (MT-027): the slot the out-of-process server enqueues into and the
    /// frame loop drains. Exposed so a test (or the over-the-wire server) can share the SAME channel the
    /// running shell drains, proving a connected client steers the live app.
    pub fn mcp_action_channel(&self) -> Arc<Mutex<crate::mcp::ActionChannel>> {
        self.mcp_action_channel.clone()
    }

    fn compose_worksurface_snapshot(
        &mut self,
        capture_id: String,
        screenshot: crate::visual_debugger::ScreenshotEvidence,
    ) -> crate::visual_debugger::WorksurfaceSnapshot {
        self.refresh_mcp_snapshot();

        let widget_tree = match self.mcp_snapshot.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let pane_accesskit_ids = {
            let guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            guard
                .iter()
                .map(|(pane_id, _)| {
                    (
                        pane_id.as_ref().to_owned(),
                        guard.accesskit_id(pane_id).map(|node_id| node_id.0),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };

        crate::visual_debugger::WorksurfaceInspector::capture(
            capture_id,
            self.capture_layout_snapshot(),
            pane_accesskit_ids,
            widget_tree,
            screenshot,
        )
    }

    fn write_worksurface_snapshot(
        snapshot: &crate::visual_debugger::WorksurfaceSnapshot,
        artifact_root: &std::path::Path,
    ) -> std::io::Result<crate::visual_debugger::SnapshotWriteReceipt> {
        let receipt = crate::visual_debugger::WorksurfaceInspector::write_json(snapshot, artifact_root)?;
        crate::diagnostics::record_with(
            handshake_diag_ring::DiagEventCode::Other,
            handshake_diag_ring::DiagPhase::End,
            handshake_diag_ring::DiagSeverity::Info,
            0,
            snapshot.internal_diagnostics.timestamp_nanos,
            snapshot.internal_diagnostics.counter_a_value,
            snapshot.internal_diagnostics.counter_b_value,
            0,
            snapshot.internal_diagnostics.timestamp_nanos,
        );

        Ok(receipt)
    }

    fn publish_worksurface_receipt(&mut self, receipt: &crate::visual_debugger::SnapshotWriteReceipt) {
        self.worksurface_inspector_last_dump = Some(format!(
            "Wrote worksurface snapshot: {} ({} bytes)",
            receipt
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("worksurface-snapshot.json"),
            receipt.bytes
        ));
    }

    fn queue_worksurface_snapshot(&mut self) -> std::io::Result<()> {
        if self.worksurface_inspector_pending.is_some() { return Ok(()); }
        let root = crate::visual_debugger::validate_external_artifact_root(
            &crate::visual_debugger::default_artifact_root(),
        )?;
        let window = self.mcp_window_registry().get(crate::mcp::MAIN_WINDOW_ID)
            .map_err(std::io::Error::other)?;
        let capture_id = crate::visual_debugger::WorksurfaceInspector::new_capture_id();
        let mut snapshot = self.compose_worksurface_snapshot(capture_id.clone(),
            crate::visual_debugger::ScreenshotEvidence::Deferred {
                marker: "live_frame_pending".to_owned(), reason: "Waiting for renderer".to_owned(),
            });
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let repaint = self.frame_ctx.clone();
        std::thread::Builder::new().name("worksurface-capture".to_owned()).spawn(move || {
            snapshot.screenshot = Self::capture_worksurface_screenshot_to(&root, &capture_id, Some(&window));
            let result = Self::write_worksurface_snapshot(&snapshot, &root);
            let _ = sender.try_send(result);
            if let Some(ctx) = repaint { ctx.request_repaint(); }
        })?;
        self.worksurface_inspector_pending = Some(receiver);
        self.worksurface_inspector_last_dump = Some("Capturing worksurface snapshot…".to_owned());
        Ok(())
    }

    fn poll_worksurface_snapshot(&mut self) {
        let Some(receiver) = &self.worksurface_inspector_pending else { return; };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(std::io::Error::other("capture worker disconnected")),
        };
        self.worksurface_inspector_pending = None;
        match result {
            Ok(receipt) => self.publish_worksurface_receipt(&receipt),
            Err(error) => self.worksurface_inspector_last_dump = Some(format!("Worksurface snapshot failed: {error}")),
        }
    }

    fn capture_worksurface_screenshot_to(
        artifact_root: &std::path::Path,
        capture_id: &str,
        window: Option<&crate::mcp::argus::RegisteredWindow>,
    ) -> crate::visual_debugger::ScreenshotEvidence {
        let screenshot = match window.map_or_else(
            crate::mcp::screenshot::capture_handshake_window,
            crate::mcp::screenshot::capture_registered_window,
        ) {
            Ok(screenshot) => screenshot,
            Err(err) => {
                return crate::visual_debugger::ScreenshotEvidence::deferred_from_mcp_error(err);
            }
        };

        let bytes = match base64::engine::general_purpose::STANDARD
            .decode(screenshot.png_base64.as_bytes())
        {
            Ok(bytes) => bytes,
            Err(err) => {
                return crate::visual_debugger::ScreenshotEvidence::Deferred {
                    marker: "screenshot_capture_decode_failed".to_owned(),
                    reason: format!("existing MCP screenshot result could not decode: {err}"),
                };
            }
        };
        if let Err(err) = std::fs::create_dir_all(artifact_root) {
            return crate::visual_debugger::ScreenshotEvidence::Deferred {
                marker: "screenshot_capture_write_failed".to_owned(),
                reason: format!(
                    "could not create screenshot artifact root {}: {err}",
                    artifact_root.display()
                ),
            };
        }

        let path = artifact_root.join(format!(
            "worksurface-screenshot-{}.png",
            crate::visual_debugger::safe_capture_id(capture_id)
        ));
        if let Err(err) = std::fs::write(&path, bytes) {
            return crate::visual_debugger::ScreenshotEvidence::Deferred {
                marker: "screenshot_capture_write_failed".to_owned(),
                reason: format!("could not write {}: {err}", path.display()),
            };
        }

        crate::visual_debugger::ScreenshotEvidence::Captured {
            path,
            width: screenshot.width,
            height: screenshot.height,
        }
    }

    pub fn worksurface_inspector_last_dump(&self) -> Option<&str> {
        self.worksurface_inspector_last_dump.as_deref()
    }

    pub fn mcp_window_registry(&self) -> crate::mcp::WindowSnapshotRegistry {
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The per-session MCP token (MT-027) gating every request.
    pub fn mcp_token(&self) -> crate::mcp::SessionToken {
        self.mcp_token.clone()
    }

    /// The bound MCP transport handle (MT-027), if the server is running (production shell only).
    pub fn mcp_server(&self) -> Option<&crate::mcp::SwarmMcpServer> {
        self.mcp_server.as_ref()
    }

    /// Shared handle to the pane registry (for tests and future concurrent agent/operator wiring).
    pub fn pane_registry(&self) -> Arc<Mutex<PaneRegistry>> {
        self.pane_registry.clone()
    }

    /// Active base theme (for tests / future settings binding).
    pub fn current_theme(&self) -> HsTheme {
        self.current_theme
    }

    /// MT-033: the Stage pane's currently-staged content (a clone; for tests asserting the shell drain
    /// delivered routed content into the mounted pane). MT-066 REMEDIATION: reads through the ONE shared
    /// `Arc<Mutex<StagePane>>` the bottom panel and the dockable Stage pane both render.
    pub fn stage_content(&self) -> StageContent {
        self.stage_pane
            .lock()
            .map(|p| p.content.clone())
            .unwrap_or_else(|p| p.into_inner().content.clone())
    }

    /// MT-033: whether the Stage pane (bottom panel) is currently shown.
    pub fn stage_panel_open(&self) -> bool {
        self.stage_panel_open
    }

    /// Open/focus the one docked Stage factory. `stage_panel_open` remains the observable logical
    /// route-open flag for compatibility, but no second bottom host is rendered.
    fn open_stage_surface(&mut self, ctx: &egui::Context) {
        self.remember_stage_embed_target();
        self.stage_panel_open = true;
        let stage_type = crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::STAGE_PANE_LABEL,
        );
        if !self.activate_unique_stage_tab(&stage_type) {
            self.open_content_on_active_pane(stage_type, None);
        }
        ctx.request_repaint();
    }

    /// Retain the exact editor active before Stage takes over its tab. A Stage-to-Stage open leaves the
    /// previous target intact so the in-pane embed action returns to the original editor.
    fn remember_stage_embed_target(&mut self) {
        let Some(pane_id) = self.active_pane.as_ref() else {
            return;
        };
        let Some(tab) = self
            .tab_bar_states
            .get(pane_id)
            .and_then(|bar| bar.active())
        else {
            return;
        };
        if tab.pane_type
            == crate::editor_pane_factories::placeholder_pane_type(
                crate::editor_pane_factories::STAGE_PANE_LABEL,
            )
        {
            return;
        }

        let pane_id = pane_id.as_ref().to_owned();
        let target = if tab.pane_type == PaneType::AtelierEditor {
            tab.content_id
                .clone()
                .filter(|id| !id.trim().is_empty())
                .or_else(|| {
                    self.editor_mounts
                        .secondary
                        .canvas.view
                        .lock()
                        .ok()
                        .map(|board| board.canvas_block_id.clone())
                        .filter(|id| !id.trim().is_empty())
                })
                .map(|canvas_id| crate::stage_pane::EmbedTarget::Canvas { pane_id, canvas_id })
        } else {
            self.active_rich_document_id()
                .filter(|id| !id.trim().is_empty())
                .map(|document_id| crate::stage_pane::EmbedTarget::Note {
                    pane_id,
                    document_id,
                })
        };
        if let Some(target) = target {
            if self.stage_embed_target.as_ref() != Some(&target) {
                self.stage_embed_target = Some(target);
                self.stage_embed_target_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
    }

    fn retained_stage_embed_target_is_live(&self, target: &crate::stage_pane::EmbedTarget) -> bool {
        match target {
            crate::stage_pane::EmbedTarget::Note {
                pane_id,
                document_id,
            } => self
                .tab_bar_states
                .get(&PaneId::from(pane_id.as_str()))
                .is_some_and(|bar| {
                    bar.tabs.iter().any(|tab| {
                        tab.pane_type == PaneType::LoomWikiPage
                            && tab.content_id.as_deref() == Some(document_id.as_str())
                    })
                }),
            crate::stage_pane::EmbedTarget::Canvas { pane_id, canvas_id } => {
                let tab_live = self
                    .tab_bar_states
                    .get(&PaneId::from(pane_id.as_str()))
                    .is_some_and(|bar| {
                        bar.tabs
                            .iter()
                            .any(|tab| tab.pane_type == PaneType::AtelierEditor)
                    });
                let board_live = self
                    .editor_mounts
                    .secondary
                    .canvas.view
                    .lock()
                    .map(|board| board.canvas_block_id == *canvas_id)
                    .unwrap_or(false);
                tab_live && board_live
            }
        }
    }

    fn invalidate_stale_stage_embed_target(&mut self) {
        let stale = self
            .stage_embed_target
            .as_ref()
            .is_some_and(|target| !self.retained_stage_embed_target_is_live(target));
        if stale {
            self.stage_embed_target = None;
            self.stage_embed_target_epoch
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Focus the shell-wide Stage tab and remove duplicate Stage tabs left by older pane-local open
    /// behavior. A stable `stage-pane` AccessKit id must identify exactly one live host regardless of
    /// which editor pane was active when Stage was opened or routed.
    fn activate_unique_stage_tab(&mut self, stage_type: &PaneType) -> bool {
        let mut pane_ids = self.tab_bar_states.keys().cloned().collect::<Vec<_>>();
        pane_ids.sort();
        let Some(canonical_pane) = pane_ids.iter().find_map(|pane_id| {
            self.tab_bar_states.get(pane_id).and_then(|bar| {
                bar.tabs
                    .iter()
                    .any(|tab| tab.pane_type == *stage_type && tab.content_id.is_none())
                    .then(|| pane_id.clone())
            })
        }) else {
            return false;
        };

        for pane_id in pane_ids {
            let Some(bar) = self.tab_bar_states.get_mut(&pane_id) else {
                continue;
            };
            let stage_indices = bar
                .tabs
                .iter()
                .enumerate()
                .filter_map(|(index, tab)| {
                    (tab.pane_type == *stage_type && tab.content_id.is_none()).then_some(index)
                })
                .collect::<Vec<_>>();
            if pane_id == canonical_pane {
                if let Some(&index) = stage_indices.first() {
                    for &duplicate in stage_indices.iter().skip(1).rev() {
                        let _ = bar.take_tab(duplicate);
                    }
                    bar.activate(index);
                }
            } else {
                for &index in stage_indices.iter().rev() {
                    let _ = bar.take_tab(index);
                }
            }
        }
        self.active_pane = Some(canonical_pane);
        true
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

    fn dispatch_find_in_files_target_on_pane(
        &mut self,
        pane_id: &PaneId,
        target: &handshake_app_state_search_hits::Target,
    ) -> bool {
        use handshake_app_state_search_hits::Target;

        let pane = pane_id.as_ref();
        match target {
            Target::Document { document_id } => {
                self.ensure_rich_document_workspace();
                let opened = self
                    .open_navigator_tab_in_pane(
                        pane,
                        PaneType::LoomWikiPage,
                        document_id.clone(),
                        document_id,
                    )
                    .is_some();
                if opened {
                    self.editor_mounts
                        .rich_documents
                        .set_active_view(Some(document_id), Some(pane_id));
                    if let Ok(mut rich) = self.rich_state_for_document(Some(document_id)).lock() {
                        rich.request_editor_focus();
                    }
                }
                opened
            }
            Target::LoomBlock { block_id }
                if page_of(PaneType::LoomBlock, Some(block_id)) == PaneType::LoomWikiPage =>
            {
                let note = Target::Document { document_id: block_id.clone() };
                self.dispatch_find_in_files_target_on_pane(pane_id, &note)
            }
            Target::LoomBlock { block_id } => {
                let opened = self
                    .open_navigator_tab_in_pane(
                        pane,
                        PaneType::LoomBlock,
                        block_id.clone(),
                        block_id,
                    )
                    .is_some();
                if opened {
                    self.editor_mounts.secondary.sidebar.show_block(block_id);
                }
                opened
            }
            Target::BlockCollectionView { view_block_id } => {
                let opened = self
                    .open_navigator_tab_in_pane(
                        pane,
                        Self::block_collections_pane_type(),
                        view_block_id.clone(),
                        view_block_id,
                    )
                    .is_some();
                if opened {
                    self.editor_mounts.secondary.collection.show(view_block_id);
                }
                opened
            }
            Target::CodeSymbol { symbol_entity_id } => {
                crate::quick_switcher::ShellNavigator::open_code_symbol_in_pane(
                    self,
                    pane,
                    symbol_entity_id,
                )
                .opened()
            }
            Target::WorkPacket { wp_id } => self
                .open_navigator_tab_in_pane(pane, PaneType::KernelDcc, format!("WP:{wp_id}"), wp_id)
                .is_some(),
            Target::MicroTask { mt_id, wp_id } => self
                .open_navigator_tab_in_pane(
                    pane,
                    PaneType::KernelDcc,
                    format!("MT:{}:{mt_id}", wp_id.as_deref().unwrap_or_default()),
                    mt_id,
                )
                .is_some(),
            Target::UserManual { slug } => self
                .open_navigator_tab_in_pane(pane, PaneType::UserManual, slug.clone(), slug)
                .is_some(),
            Target::WikiPage { projection_id } => self
                .open_navigator_tab_in_pane(
                    pane,
                    crate::editor_pane_factories::placeholder_pane_type(
                        crate::editor_pane_factories::WIKI_PAGE_PANE_LABEL,
                    ),
                    projection_id.clone(),
                    projection_id,
                )
                .is_some(),
            Target::Unsupported => false,
        }
    }

    /// The exact `(pane, pane_type, content_id)` a Find-in-Files navigation target must mount. The
    /// code-symbol route deliberately leaves no symbol-id tab (MT-034), so its content id is `None`
    /// and only the routed pane type is required.
    fn mt029_routed_identity(
        pane_id: &PaneId,
        target: &handshake_app_state_search_hits::Target,
    ) -> Option<find_result_open::Routed> {
        use handshake_app_state_search_hits::Target;

        let (pane_type_label, content_id) = match target {
            Target::Document { document_id } => (
                PaneType::LoomWikiPage.label().to_owned(),
                Some(document_id.clone()),
            ),
            Target::LoomBlock { block_id } => (
                page_of(PaneType::LoomBlock, Some(block_id)).label().to_owned(),
                Some(block_id.clone()),
            ),
            Target::BlockCollectionView { view_block_id } => (
                Self::block_collections_pane_type().label().to_owned(),
                Some(view_block_id.clone()),
            ),
            Target::WikiPage { projection_id } => (
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::WIKI_PAGE_PANE_LABEL,
                )
                .label()
                .to_owned(),
                Some(projection_id.clone()),
            ),
            Target::UserManual { slug } => {
                (PaneType::UserManual.label().to_owned(), Some(slug.clone()))
            }
            Target::WorkPacket { wp_id } => (
                PaneType::KernelDcc.label().to_owned(),
                Some(format!("WP:{wp_id}")),
            ),
            Target::MicroTask { mt_id, wp_id } => (
                PaneType::KernelDcc.label().to_owned(),
                Some(format!("MT:{}:{mt_id}", wp_id.clone().unwrap_or_default())),
            ),
            Target::CodeSymbol { .. } => {
                (PaneType::CodeSymbol.label().to_owned(), None)
            }
            Target::Unsupported => return None,
        };
        Some(find_result_open::Routed {
            pane_id: pane_id.as_ref().to_owned(),
            pane_type_label,
            content_id,
        })
    }

    /// Drain the exact shared queue populated by the mounted Find-in-Files pane. Each request is
    /// fail-closed against its captured workspace and origin pane before exact-pane dispatch.
    fn drain_find_in_files_open_requests(&mut self) -> usize {
        let (open_hit_requests, current_workspace): (
            Vec<crate::find_in_files::FindInFilesOpenRequest>,
            Option<String>,
        ) = self
            .find_in_files_shared
            .lock()
            .map(|mut shared| {
                (
                    std::mem::take(&mut shared.open_requests),
                    shared.workspace_id.clone(),
                )
            })
            .unwrap_or_default();
        let mut dispatched = 0usize;
        for request in open_hit_requests {
            if current_workspace.as_deref() != Some(request.workspace_id.as_str())
                || !self.tab_bar_states.contains_key(&request.origin_pane_id)
            {
                continue;
            }
            if let Some(target) = Some(request.hit.target()).filter(|target| target.enabled()) {
                // MT-029 V5: capture the EXACT routed identity this dispatch must produce, so the
                // shell-owned navigation observer terminalises on the mounted tab and never on the
                // click merely being consumed.
                let routed = Self::mt029_routed_identity(&request.origin_pane_id, &target);
                let opened =
                    self.dispatch_find_in_files_target_on_pane(&request.origin_pane_id, &target);
                if opened {
                    if let Some(routed) = routed {
                        self.observed.routed_find_result = Some(routed);
                    }
                }
                dispatched += usize::from(opened);
            }
        }
        dispatched
    }

    /// Request that `pane_id` be popped out into its own OS window on the next frame (MT-008). The
    /// request is applied at the top of `ui()`; the pane's record stays in the registry. Public so a
    /// future MT-019 pane-header action, a test, or an out-of-process driver can trigger a pop-out
    /// without inventing UI that belongs to a later MT.
    pub fn request_pop_out(&mut self, pane_id: PaneId) {
        self.pop_out_request = Some(pane_id);
    }

    /// Whether a pane currently renders into a detached pop-out window (test / snapshot visibility).
    pub fn is_popped_out(&self, pane_id: &PaneId) -> bool {
        self.popout_manager.is_popped_out(pane_id)
    }

    /// Read-only view of the pop-out manager (tests / MT-009 snapshot wiring).
    pub fn popout_manager(&self) -> &PopOutManager {
        &self.popout_manager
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

    /// The active content-presentation mode (MT-015 VIEW menu). Read by tests + the View Mode checkmark.
    pub fn view_mode(&self) -> ViewMode {
        self.view_mode
    }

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

    /// Dispatch a command id picked in the palette (MT-016) into the existing shell state-mutation
    /// paths, the native mirror of the React `onAction` handler. Returns `true` if app state changed
    /// (so the caller can request a repaint + let the layout change-detector schedule a save). Editor
    /// (`editor.*`) commands are guarded on an active document (red-team R5/MC5); since the native
    /// editor surface is a future MT, they are currently always skipped with a logged warning rather
    /// than panicking. An unknown id is a safe no-op with a logged warning.
    fn dispatch_palette_action(&mut self, ctx: &egui::Context, command_id: &str) -> bool {
        if let Some(module) = ModuleId::from_data_id(command_id) {
            let changed = self.set_module(module);
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, command_id);
            return changed;
        }
        match command_id {
            "usermanual.open" => self.navigate_to_tab("user-manual"),
            "usermanual.search" => {
                if !self.navigate_to_tab("user-manual") {
                    return false;
                }
                self.editor_mounts.secondary.manual_state
                    .lock().unwrap_or_else(|e| e.into_inner())
                    .search_focus_requested = true;
                true
            }
            "settings.open" => {
                self.open_settings();
                true
            }
            crate::command_registry::CMD_TERMINAL_OPEN_WORKSPACE => self.open_workspace_terminal(),
            crate::command_registry::CMD_MODEL_SESSION_LAUNCH_WORKSPACE => {
                self.open_model_launch()
            }
            "theme.toggle" => {
                self.current_theme = self.current_theme.toggled();
                self.apply_settings_outcome(crate::settings_dialog::SettingsOutcome::ThemeChanged(
                    handshake_app_state_settings::model::WorkspaceTheme::from(self.current_theme),
                ));
                self.apply_theme_if_changed(ctx);
                true
            }
            "viewmode.toggle" => {
                self.view_mode = self.view_mode.toggled();
                true
            }
            "layout.reset" => {
                // Mirror the VIEW > Reset Layout arm-then-confirm safety (red-team MC7): arming, not an
                // immediate wipe.
                self.arm_reset_layout();
                true
            }
            "swarmboard.open" => self.navigate_to_tab("swarm"),
            "swarmdiagnostics.open" => self.navigate_to_tab("swarm-lane-diagnostics"),
            "inferencelab.open" => self.navigate_to_tab("inference-lab"),
            "flightrecorder.open" => {
                // MT-036: opening Flight Recorder is an operator-requested observation of the
                // current EventLedger state, not merely tab navigation. The pane may already
                // have consumed its one-time mount load before later editor events were emitted,
                // so every explicit open queues a refresh. `drive_flight_recorder_pane` preserves
                // this flag while another GET is active and starts the queued refresh after that
                // delivery, avoiding both stale rows and overlapping requests.
                self.editor_mounts
                    .secondary
                    .fr_load_requested
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.navigate_to_tab("flight-recorder")
            }
            "pane.next" => self.focus_pane(true),
            "pane.prev" => self.focus_pane(false),
            "drawer.project.toggle" => {
                self.left_rail_open = !self.left_rail_open;
                true
            }
            "drawer.bottom.toggle" => {
                self.bottom_drawer_open = !self.bottom_drawer_open;
                true
            }
            crate::fems::memory_proposal::FEMS_PROPOSE_COMMAND_ID => {
                // Dispatch the SAME registered shared-bus command used by MCP/agent callers. Its handler
                // captures the workspace-versioned selection + emitter and stages a one-shot request; the
                // mounted app consumes that request immediately when the palette owns this frame (or at
                // frame start for external callers). No palette-only proposal builder or selection path.
                let bus = crate::interop::InteractionBus::get_or_init(ctx);
                let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                    crate::fems::memory_proposal::register_propose_to_memory_command(bus);
                    let dispatched = bus.dispatch_command(
                        ctx,
                        crate::fems::memory_proposal::FEMS_PROPOSE_COMMAND_ID,
                    );
                    let pending = dispatched
                        .then(|| bus.take_pending_memory_proposal_request())
                        .flatten();
                    (dispatched, pending)
                })
                .unwrap_or((false, None));
                if let Some(request) = dispatched.1 {
                    self.draft_memory_proposal(request);
                }
                dispatched.0
            }
            "interop.route-to-stage" => {
                // WP-KERNEL-012 MT-033 (E5 — route-to-Stage): dispatch the Route-to-Stage command on the
                // shared MT-031 InteractionBus. The bus command opens/focuses the local Stage pane with
                // whatever content the focused pane staged (a selection / document / CKC item) via
                // `route_to_stage`. The bus is the single melt-together command surface (the
                // context-menu "Route to Stage" path stages content THEN dispatches the same command); the
                // palette entry dispatches the command so it is discoverable + runnable out-of-process.
                // Registering the command is idempotent, so a first palette use wires it up.
                let mt033_target = self.dispatched_target().filter(|target| {
                    matches!(
                        target.as_str(),
                        "menu.editors.route-to-stage"
                            | "command-palette.option.hs-stage-palette-route"
                    )
                });
                let bus = crate::interop::InteractionBus::get_or_init(ctx);
                let rich_state = self.active_rich_state();
                let route = rich_state
                    .lock()
                    .ok()
                    .and_then(|state| state.stage_route_content());
                let causal_action_id = format!("stage-route-{}", uuid::Uuid::now_v7().simple());
                let retained_route = route.map(|content| {
                    let content_kind = content.content_kind().to_owned();
                    crate::interop::PendingStageRoute::new(
                        content,
                        content_kind,
                        Some(causal_action_id.clone()),
                        self.active_pane
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| "stage-route-source".to_owned()),
                        self.active_project_id.clone(),
                    )
                });
                let (dispatched, admitted_route, admitted_error) =
                    crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                        bus.register_route_to_stage_command();
                        if let Some(route) = retained_route.as_ref() {
                            let dispatched = bus.admit_stage_route(ctx, route.clone());
                            let admitted = dispatched
                                .then(|| bus.pending_stage_route().cloned())
                                .flatten();
                            (dispatched, admitted, None)
                        } else {
                            let dispatched = bus.route_to_stage_error_correlated(
                                ctx,
                                "Route to Stage unavailable: activate a saved rich document first.",
                                Some(&causal_action_id),
                            );
                            let admitted = dispatched
                                .then(|| bus.pending_stage_error().cloned())
                                .flatten();
                            (dispatched, None, admitted)
                        }
                    })
                    .unwrap_or((false, None, None));
                if let Some(target) = mt033_target.as_deref() {
                    let mt033_semantic = self.stage_route_semantic(target);
                    if let Some(route) = admitted_route.as_ref() {
                        let admitted_causal = route
                            .causal_action_id
                            .clone()
                            .expect("MT-033 model route always carries its generated causal id");
                        self.observed.stage_action.begin_route_success(Instant::now(), target,
                            mt033_semantic,
                            route.receipt.event_id.clone(),
                            admitted_causal,
                        );
                    } else if let Some(error) = admitted_error.as_ref() {
                        self.observed.stage_action.begin_route_error(Instant::now(), target,
                            mt033_semantic,
                            error.request_id.clone(),
                            error.causal_action_id.clone(),
                        );
                    } else {
                        self.observed.stage_action
                            .begin(Instant::now(), target, mt033_semantic);
                        self.observed.stage_action.failed_for(
                            target,
                            "Route to Stage is busy; another exact request is pending.".to_owned(),
                            serde_json::json!({
                                "typed_outcome": "route_busy",
                                "stage_content": "unchanged",
                            })
                            .to_string(),
                        );
                    }
                }
                if !dispatched {
                    if let Some(route) = retained_route {
                        if let Ok(mut stage) = self.stage_pane.lock() {
                            stage.set_route_busy(route);
                        }
                    } else if let Ok(mut stage) = self.stage_pane.lock() {
                        stage.set_route_error(
                            "Route to Stage unavailable: activate a saved rich document first.",
                        );
                    }
                    // `set_route_busy`/`set_route_error` clear stale pane-local embed status. Restore a
                    // recovery surface only when the shell still owns the exact immutable receipt.
                    if let Some(pending) = self.stage_embed_ledger_retry.as_ref() {
                        let error = pending
                            .last_error
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| {
                                "exact EventLedger acknowledgement remains pending".to_owned()
                            });
                        let outcome = stage_ledger_pending_outcome(pending, error);
                        if let Ok(mut stage) = self.stage_pane.lock() {
                            stage.last_embed_back = Some(outcome);
                        }
                    }
                }
                // A successful route must land the operator on the same canonical Stage surface that
                // received the content. Previously only the contended/error fallback opened Stage,
                // leaving a successful route on the source editor with a stale AccessKit Stage node;
                // an accessibility click against that non-rendered node could never request embed-back.
                // Open while the source editor is still active so `remember_stage_embed_target` retains
                // the exact note/canvas target for the return leg.
                self.open_stage_surface(ctx);
                dispatched
            }
            crate::interop::CMD_EMBED_STAGE_CAPTURE => {
                // WP-KERNEL-012 MT-066 REMEDIATION (operator reopen item 4 — the embed-back leg is now
                // LIVE, no longer a dead-in-prod no-op). The "Embed Stage Capture" palette row:
                //   (a) registers + dispatches the ONE named bus command (idempotent WRAP-not-fork, exactly
                //       as route-to-stage does),
                //   (b) sets `stage_embed_requested` so the per-frame `drive_secondary_mounts` embed-back
                //       drain runs the privileged create and exact-byte retrieval off the tokio runtime
                //       handle (StageClient::production -> create_stage_capture -> fetch_stage_artifact ->
                //       StagePane::capture_and_embed_back),
                //       delivering the typed outcome onto the SHARED Stage pane (the same flag the in-pane
                //       "Capture -> Embed back" button sets — one drain, two triggers), and
                //   (c) opens/focuses the Stage round-trip DOCK surface (StagePaneMount -> show_round_trip)
                //       so the operator ENDS UP looking at the surface that renders the outcome banner.
                // Any missing create/descriptor/content route remains an honest EndpointAbsent banner;
                // integrity, target, and insertion failures likewise remain visible rather than fabricated.
                let bus = crate::interop::InteractionBus::get_or_init(ctx);
                let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                    crate::interop::register_embed_stage_capture_command(bus);
                    bus.dispatch_command(ctx, crate::interop::CMD_EMBED_STAGE_CAPTURE)
                })
                .unwrap_or(false);
                self.editor_mounts
                    .secondary
                    .stage_embed_requested
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.open_stage_surface(ctx);
                // The operator-visible Stage surface opened even when the bus was briefly contended;
                // the per-frame embed request remains armed and will surface its typed outcome there.
                dispatched || self.stage_panel_open
            }
            // ── WP-KERNEL-012 E11 remediation wave: the `view.*` operator open routes for the previously
            // ORPHANED side panes. Each opens the named pane on the active work surface through the SAME
            // `open_content_on_active_pane` primitive every other open route uses.
            crate::command_registry::CMD_VIEW_RELEVANT_MEMORY => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::RELEVANT_MEMORY_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_STAGE => {
                self.open_stage_surface(ctx);
                true
            }
            crate::command_registry::CMD_VIEW_ATELIER => {
                let target = "menu.view.toggle-atelier";
                let attributed = self.dispatched_target().as_deref() == Some(target);
                if attributed {
                    let semantic = serde_json::json!({
                        "action": "toggle-atelier-panel",
                        "target": target,
                        "expected_panel": crate::atelier_side_panel::PANEL_AUTHOR_ID,
                    })
                    .to_string();
                    self.observed.stage_action.begin(Instant::now(), target, semantic);
                }
                self.atelier_panel_open = !self.atelier_panel_open;
                if attributed {
                    self.observed.stage_action.applied_for(
                        target,
                        serde_json::json!({
                            "panel_author_id": crate::atelier_side_panel::PANEL_AUTHOR_ID,
                            "panel_open": self.atelier_panel_open,
                        })
                        .to_string(),
                    );
                }
                ctx.request_repaint();
                true
            }
            crate::command_registry::CMD_VIEW_TAGS => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::TAGS_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_SIDEBAR => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::SIDEBAR_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_BLOCK_COLLECTIONS => self
                .open_content_on_active_pane(
                    crate::editor_pane_factories::placeholder_pane_type(
                        crate::editor_pane_factories::BLOCK_COLLECTIONS_PANE_LABEL,
                    ),
                    None,
                ),
            crate::command_registry::CMD_VIEW_OUTLINE => {
                self.open_outline();
                true
            }
            crate::command_registry::CMD_VIEW_GRAPH => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::GRAPH_VIEW_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_FOLDERS => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::FOLDER_TREE_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_OUTGOING_LINKS => self.open_content_on_active_pane(
                crate::editor_pane_factories::placeholder_pane_type(
                    crate::editor_pane_factories::OUTGOING_LINKS_PANE_LABEL,
                ),
                None,
            ),
            crate::command_registry::CMD_VIEW_JOURNAL => {
                self.open_content_on_active_pane(PaneType::LoomDailyJournal, None)
            }
            crate::command_registry::CMD_AGENDA_TODAY => {
                let today = self.sync_calendar_today();
                let events = &self.editor_mounts.secondary.calendar.events;
                events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(crate::graph::daily_journal_panel::DailyJournalEvent::DateNavigated(today));
                true
            }
            crate::command_registry::CMD_VIEW_DIFF_MERGE => {
                // WP-KERNEL-012 MT-009 REMEDIATION: the palette route now CONSTRUCTS a real diff when
                // the mounted rich document's SaveManager sits in a save CONFLICT (server vs local —
                // the two real buffers the shell holds); otherwise it clears any previous diff and opens
                // the pane on the honest empty state ("open one from a conflict dialog or the palette").
                // Previously this only opened the pane and `diff_slot` was NEVER populated (a permanent
                // empty state), and a later no-conflict open could leave a stale prior diff visible.
                self.open_diff_from_save_conflict();
                self.open_content_on_active_pane(
                    crate::editor_pane_factories::placeholder_pane_type(
                        crate::editor_pane_factories::DIFF_MERGE_PANE_LABEL,
                    ),
                    None,
                )
            }
            // ── WP-KERNEL-012 wave-6 (S6 item 1): the CORE native-editor surface open routes. Each opens
            // its real host-mounted editor pane on the active work surface through the SAME
            // `open_content_on_active_pane` primitive every other open route uses (MT-079/080 registered
            // the live factories over these PaneTypes, so none is a placeholder no-op).
            crate::command_registry::CMD_VIEW_CODE_EDITOR => {
                self.open_content_on_active_pane(PaneType::CodeSymbol, None)
            }
            crate::command_registry::CMD_VIEW_RICH_NOTE => {
                self.open_content_on_active_pane(PaneType::LoomWikiPage, None)
            }
            crate::command_registry::CMD_VIEW_WIKI_PROJECTION => {
                self.open_last_wiki_page(ctx)
            }
            crate::command_registry::CMD_VIEW_CANVAS => {
                self.open_content_on_active_pane(PaneType::AtelierEditor, None)
            }
            crate::command_registry::CMD_VIEW_LOOM_SEARCH => {
                self.open_content_on_active_pane(PaneType::LoomSearchV2, None)
            }
            crate::command_registry::CMD_VIEW_FIND_IN_FILES => {
                self.open_content_on_active_pane(PaneType::FindInFiles, None)
            }
            // WP-KERNEL-012 MT-098 (operator menu-bar gap closeout): open the mounted Runtime Chat pane on
            // the active work surface. The `ChatPaneFactory` registered over `PaneType::RuntimeChat` renders
            // the shared runtime-chat panel, so this is a REAL open (not a placeholder no-op).
            crate::command_registry::CMD_VIEW_CHAT => {
                self.open_content_on_active_pane(PaneType::RuntimeChat, None)
            }
            // WP-KERNEL-012 MT-069 (E11 menu wire-up): the editor FILE/EDIT menu + palette commands MT-079
            // host-mounted. Route through the ONE shared dispatcher the menu bar also calls, so the palette
            // path and the menu path are the SAME single substrate (RISK-001: no forked dispatch). The
            // `workbench.*` command-palette/quick-open ids and every `editor.{file,edit,find}.*` id resolve
            // there. (The rich-text `editor.format.*` / `editor.block.*` etc. catalog commands stay disabled
            // and are not dispatched, so they never reach here as an enabled Run.)
            id if crate::command_registry::all_commands().iter().any(|c| {
                c.id == id && c.kind == crate::command_registry::CommandKind::EditorMenu
            }) =>
            {
                self.dispatch_editor_command(ctx, id)
            }
            id if id.starts_with("editor.") => {
                // A rich-text editor format/block command dispatched through the palette is guarded
                // (red-team R5/MC5) so it never panics with no active document. These rows are disabled
                // (no pinned rich-text document yet), so a Run should not reach here; log + skip if it does
                // rather than fake an edit.
                tracing::warn!("palette: editor command {id} skipped (no active editor document)");
                false
            }
            other => {
                tracing::warn!("palette: unknown command id {other}");
                false
            }
        }
    }

    /// WP-KERNEL-012 MT-069 (E11 menu wire-up): the ONE dispatcher both the top menu bar and the command
    /// palette route the editor FILE/EDIT commands through, so menu-driven and palette-driven editor
    /// actions share ONE code path (RISK-001: no forked dispatch; the menu handler contains no inline
    /// editor logic — it only routes by command id to here). Each id is wired to the EXISTING shell single
    /// substrate, NOT a new code path:
    ///
    /// - **Undo / Redo** dispatch the registered [`CMD_UNDO`]/[`CMD_REDO`] on the shared MT-031
    ///   [`InteractionBus`](crate::interop::InteractionBus), which resolves the FOCUSED pane and pops the
    ///   MT-035 unified-undo scope — the SAME entry the keyboard Ctrl+Z/Ctrl+Y path reaches, so menu undo
    ///   and keyboard undo share one stack (AC-004 / MC-002 / RISK-002).
    /// - **Cut / Copy / Paste / Select All** dispatch the registered [`CMD_CUT`]/[`CMD_COPY`]/[`CMD_PASTE`]/
    ///   [`CMD_SELECT_ALL`] on the bus (the MT-031 shared clipboard + selection substrate).
    /// - **Find** dispatches [`CMD_FIND`]; **Find/Replace in Files** opens the MT-029 `FindInFiles` surface
    ///   pane (the existing workspace-search route).
    /// - **Save / Save All / Save As / Export** route to the MT-020 editor save path via the mounted code
    ///   pane's command channel (`request_save_for_host`), recording `last_editor_command` so the dispatch
    ///   is observable; the editor command owns the handshake_core write — the shell never writes directly
    ///   and never opens a local-database/shell-local path — SQLite is banned outright
    ///   (AC-004 / MC-004 / RISK-004).
    /// - **Command Palette / Quick Switcher** open the ONE WP-011 palette / switcher (no second palette).
    /// - **GO-nav ids** ([`is_go_nav_pending`](crate::command_registry::is_go_nav_pending)) whose owning
    ///   command is not yet registered emit a typed LOGGED no-op — never `todo!()`/`unimplemented!()`/
    ///   `panic!()` (AC-003 / AC-006 / MC-003).
    ///
    /// Returns `true` when the dispatch produced an observable effect (so the caller requests a repaint),
    /// `false` for a logged no-op. The bus commands are registered idempotently at the dispatch site (the
    /// same WRAP-not-fork pattern the route-to-stage / propose-to-memory arms use), so a first dispatch
    /// wires them up without forking the editor-pane mount logic.
    fn dispatch_editor_command(&mut self, ctx: &egui::Context, command_id: &str) -> bool {
        use crate::command_registry as cr;
        use crate::interop::{InteractionBus, CMD_UNDO_CROSS_PANE};

        // GO-nav ids whose owner has not yet registered the live code-nav command: a typed logged no-op
        // (never a panic), keeping the item honestly inert until its owner MT lands (AC-003 / MC-003).
        if cr::is_go_nav_pending(command_id) {
            tracing::info!(
                "editor command {command_id} not yet available (GO-nav owner unregistered); no-op"
            );
            return false;
        }

        match command_id {
            // ── Undo / Redo -> MT-035 unified-undo scope via the shared bus (one stack, menu+keyboard) ──
            cr::CMD_EDITOR_EDIT_UNDO | cr::CMD_EDITOR_EDIT_REDO
                if self.undo_target_pane(ctx).is_some_and(|pane| {
                    self.editor_target_for_pane(&pane) == Some(ActiveEditorTarget::Rich)
                        && !self.note_takes_edits(self.note_view_in(&pane))
                }) => false,
            cr::CMD_EDITOR_EDIT_UNDO => {
                let mt035_target = "menu.edit.undo";
                if let Some(semantic) = self.dispatched_semantic(mt035_target) {
                    let baseline = self.undo_baseline(ctx);
                    self.observed.unified_undo
                        .begin(Instant::now(), mt035_target, semantic, baseline);
                }
                self.publish_undo_documents(ctx);
                let bus = InteractionBus::get_or_init(ctx);
                let target = self.undo_target_pane(ctx);
                let cross_only = target
                    .as_ref()
                    .is_some_and(|pane| self.undo_target_is_cross_only(pane));
                let dispatched = InteractionBus::with_try_lock(&bus, |b| match target {
                    Some(pane) => {
                        b.set_undo_focus_owner(pane.clone(), cross_only);
                        if cross_only {
                            b.undo_cross_pane().is_some()
                        } else {
                            b.undo(&pane).is_some()
                        }
                    }
                    None => b.undo_cross_pane().is_some(),
                })
                .unwrap_or(false);
                ctx.request_repaint();
                dispatched
            }
            cr::CMD_EDITOR_EDIT_REDO => {
                self.publish_undo_documents(ctx);
                let bus = InteractionBus::get_or_init(ctx);
                let target = self.undo_target_pane(ctx);
                let cross_only = target
                    .as_ref()
                    .is_some_and(|pane| self.undo_target_is_cross_only(pane));
                let dispatched = InteractionBus::with_try_lock(&bus, |b| match target {
                    Some(pane) => {
                        b.set_undo_focus_owner(pane.clone(), cross_only);
                        if cross_only {
                            b.redo_cross_pane().is_some()
                        } else {
                            b.redo(&pane).is_some()
                        }
                    }
                    None => b.redo_cross_pane().is_some(),
                })
                .unwrap_or(false);
                ctx.request_repaint();
                dispatched
            }
            cr::CMD_EDITOR_EDIT_UNDO_CROSS_PANE => {
                let mt035_target = "menu.edit.undo-cross-pane";
                if let Some(semantic) = self.dispatched_semantic(mt035_target) {
                    let baseline = self.undo_baseline(ctx);
                    self.observed.unified_undo
                        .begin(Instant::now(), mt035_target, semantic, baseline);
                }
                let bus = InteractionBus::get_or_init(ctx);
                let dispatched = InteractionBus::with_try_lock(&bus, |b| {
                    b.register_undo_commands();
                    b.dispatch_command(ctx, CMD_UNDO_CROSS_PANE)
                })
                .unwrap_or(false);
                ctx.request_repaint();
                dispatched
            }
            cr::CMD_EDITOR_EDIT_SHOW_UNDO_HISTORY => {
                self.undo_history_open = true;
                ctx.request_repaint();
                true
            }
            // ── Cut / Copy / Paste / Select All / Find -> MT-031 shared clipboard + selection substrate ──
            cr::CMD_EDITOR_EDIT_CUT
            | cr::CMD_EDITOR_EDIT_COPY
            | cr::CMD_EDITOR_EDIT_PASTE
            | cr::CMD_EDITOR_EDIT_SELECT_ALL
            | cr::CMD_EDITOR_FIND_FIND => {
                let chosen = match command_id {
                    // Clipboard commands follow the CARET. See `clipboard_pane`.
                    cr::CMD_EDITOR_EDIT_CUT
                    | cr::CMD_EDITOR_EDIT_COPY
                    | cr::CMD_EDITOR_EDIT_PASTE => self.clipboard_pane(ctx),
                    _ => self.command_pane(ctx),
                };
                let active_target = chosen
                    .as_ref()
                    .and_then(|pane_id| self.editor_target_for_pane(pane_id));
                match (active_target, command_id) {
                    (Some(ActiveEditorTarget::Code), cr::CMD_EDITOR_EDIT_SELECT_ALL) => {
                        let panel = self.active_mounted_code_panel();
                        panel.dispatch_action(
                            crate::code_editor::keymap::CodeEditorAction::SelectAll,
                        );
                        // A menu/palette command moves egui focus onto the menu itself, so the code
                        // pane's focus-gated per-frame publisher intentionally stays quiet. Publish the
                        // newly materialized selection at this host command boundary; otherwise FEMS,
                        // Copy, and other shared-selection consumers see the stale caret/None state.
                        if let Some(pane_id) = chosen {
                            let selection =
                                crate::code_editor::interop_adapter::selection_for(&panel, pane_id);
                            let bus = crate::interop::InteractionBus::get_or_init(ctx);
                            crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                                bus.set_selection(selection);
                            });
                        }
                        ctx.request_repaint();
                        return true;
                    }
                    (Some(target), cr::CMD_EDITOR_FIND_FIND) => {
                        return self.dispatch_shared_find_command(ctx, target);
                    }
                    (Some(ActiveEditorTarget::Rich), cr::CMD_EDITOR_EDIT_SELECT_ALL) => {
                        let rich_state = self.active_rich_state();
                        let selected = rich_state.lock().is_ok_and(|mut state| {
                            // The menu took the focus; the note gets it back with its selection.
                            state.editor_focus_pending = !state.shown_read_only;
                            state.select_all()
                        });
                        ctx.request_repaint();
                        return selected;
                    }
                    (Some(_), _) => {}
                    (None, _) => {
                        tracing::info!(
                            "editor command {command_id} requires an active editor target; no-op"
                        );
                        return false;
                    }
                }
                let chosen = chosen.expect("active editor target was checked above");
                let dispatched =
                    self.dispatch_clipboard_editor_command(ctx, &chosen, command_id);
                ctx.request_repaint();
                dispatched
            }
            // ── Find/Replace in Files -> the MT-029 FindInFiles workspace-search surface pane ──
            cr::CMD_EDITOR_FIND_REPLACE => match self.active_editor_target(ctx) {
                Some(ActiveEditorTarget::Code) => {
                    self.active_mounted_code_panel()
                        .dispatch_action(crate::code_editor::keymap::CodeEditorAction::OpenReplace);
                    ctx.request_repaint();
                    true
                }
                Some(ActiveEditorTarget::Rich) => {
                    let rich_state = self.active_rich_state();
                    if let Ok(mut state) = rich_state.lock() {
                        state.open_find_replace_for_host(true);
                    }
                    ctx.request_repaint();
                    true
                }
                None => {
                    tracing::info!("editor Replace requires an active editor target; no-op");
                    false
                }
            },
            cr::CMD_EDITOR_FIND_IN_FILES | cr::CMD_EDITOR_REPLACE_IN_FILES => {
                let replace = command_id == cr::CMD_EDITOR_REPLACE_IN_FILES;
                if !self.dispatch_shared_find_in_files_command(ctx, replace) {
                    tracing::info!("editor command {command_id} could not open Find in Files; no-op");
                    return false;
                }
                true
            }
            // ── Focused code-editor transforms/folds -> the mounted panel's real action dispatcher ────────
            cr::CMD_EDITOR_EDIT_TOGGLE_COMMENT
            | cr::CMD_EDITOR_EDIT_FORMAT_DOCUMENT
            | cr::CMD_EDITOR_FOLD_AT_CURSOR
            | cr::CMD_EDITOR_UNFOLD_AT_CURSOR
            | cr::CMD_EDITOR_FOLD_ALL
            | cr::CMD_EDITOR_UNFOLD_ALL => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                // Route the intent to the SAME `dispatch_action` entry the code editor's keymap reaches:
                // `ToggleComment` -> MT-051 `apply_line_transform(line_ops::toggle_comment)` (a real,
                // observable buffer mutation), `FormatDocument` -> MT-050 `request_format_document` (arms a
                // real `textDocument/formatting` request; a no-op + toast when no formatter is available —
                // the honest MT-050 disabled path, never a fake effect). The shell does NOT re-implement the
                // transform; it dispatches the editor's own command id to the mounted code panel
                // (`dispatch_action` takes `&self` via interior mutability), so menu + keymap share ONE path
                // (MC-001 / RISK-001). This is NOT a bare repaint — the editor buffer/request actually moves.
                let action = match command_id {
                    cr::CMD_EDITOR_EDIT_TOGGLE_COMMENT => {
                        crate::code_editor::keymap::CodeEditorAction::ToggleComment
                    }
                    cr::CMD_EDITOR_EDIT_FORMAT_DOCUMENT => {
                        crate::code_editor::keymap::CodeEditorAction::FormatDocument
                    }
                    cr::CMD_EDITOR_FOLD_AT_CURSOR => {
                        crate::code_editor::keymap::CodeEditorAction::FoldAtCursor
                    }
                    cr::CMD_EDITOR_UNFOLD_AT_CURSOR => {
                        crate::code_editor::keymap::CodeEditorAction::UnfoldAtCursor
                    }
                    cr::CMD_EDITOR_FOLD_ALL => {
                        crate::code_editor::keymap::CodeEditorAction::FoldAll
                    }
                    cr::CMD_EDITOR_UNFOLD_ALL => {
                        crate::code_editor::keymap::CodeEditorAction::UnfoldAll
                    }
                    _ => unreachable!("matched code-editor command ids above"),
                };
                let panel = self.active_mounted_code_panel();
                if command_id == cr::CMD_EDITOR_EDIT_FORMAT_DOCUMENT
                    && !panel.format_menu_descriptors()[0].enabled
                {
                    return false;
                }
                panel.dispatch_action(action);
                ctx.request_repaint();
                true
            }
            // ── MT-035: Rename Symbol / Quick Fix -> the mounted code panel (the SAME dispatch_action
            //    entry the F2 / Ctrl+. keymap chords and the editor body context menu reach). Requires an
            //    active CODE editor target; otherwise a typed logged no-op (never a fake effect). ────────
            cr::CMD_EDITOR_RENAME_SYMBOL | cr::CMD_EDITOR_QUICK_FIX => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                let action = match command_id {
                    cr::CMD_EDITOR_RENAME_SYMBOL => {
                        crate::code_editor::keymap::CodeEditorAction::RenameSymbol
                    }
                    cr::CMD_EDITOR_QUICK_FIX => {
                        crate::code_editor::keymap::CodeEditorAction::QuickFix
                    }
                    _ => unreachable!("matched rename/quick-fix command ids above"),
                };
                self.active_mounted_code_panel().dispatch_action(action);
                ctx.request_repaint();
                true
            }
            // ── Save -> SCOPED to the FOCUSED pane (MT-069 REMEDIATION) ───────────────────────────────
            cr::CMD_EDITOR_FILE_SAVE => {
                // Previously Save unconditionally invoked the RICH SaveManager AND pinged the code
                // channel — so a focused CODE pane's Ctrl+S/menu Save silently saved the (possibly
                // untouched) rich document. Now: a focused code pane routes ONLY to the code pane's
                // host-save channel (its honest typed carry state — `last_editor_command` records the
                // dispatch; the code document WRITE remains the documented typed carry, never a silent
                // rich save in its place). A focused rich/Notes pane reaches the REAL MT-020 SaveManager
                // save entry; no active editor target is a logged no-op rather than a wrong-pane save.
                let pane = self.save_pane(ctx);
                let saved = match pane.and_then(|pane| Some((self.editor_target_for_pane(&pane)?, pane))) {
                    Some((ActiveEditorTarget::Code, _)) => {
                        self.active_mounted_code_panel().request_save_for_host();
                        true
                    }
                    Some((ActiveEditorTarget::Rich, pane)) => self.save_note_view(self.note_view_in(&pane)),
                    None => self.save_active_journal(),
                };
                ctx.request_repaint();
                saved
            }
            // ── Save All -> both substrates (the "all" semantics: rich SaveManager + code channel) ───
            cr::CMD_EDITOR_FILE_SAVE_ALL => {
                if self.active_editor_target(ctx).is_none() {
                    tracing::info!("editor Save All requires an active editor target; no-op");
                    return false;
                }
                self.invoke_editor_save();
                self.active_mounted_code_panel().request_save_for_host();
                ctx.request_repaint();
                true
            }
            // ── Save As -> the REAL export path's format picker (MT-069 REMEDIATION) ──────────────────
            cr::CMD_EDITOR_FILE_SAVE_AS => {
                if self.active_editor_target(ctx) == Some(ActiveEditorTarget::Code) {
                    let pane = self.front_pane();
                    return self.save_code_as(ctx, pane);
                }
                // Save As names a NEW destination: that is the MT-020 export surface (format picker ->
                // `export_document` -> the NativeFileSaveSink rfd save dialog), NOT a silent same-id
                // SaveManager PUT (the pre-remediation lying-enabled path). Opening the picker is the
                // same entry the rich editor's own export affordance uses (one export substrate).
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Save As requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let rich_state = self.active_rich_state();
                if let Ok(mut state) = rich_state.lock() {
                    state.export_picker_open = true;
                }
                ctx.request_repaint();
                true
            }
            // ── Export Document (HTML/MD/TXT/JSON) -> the REAL export path (MT-069 REMEDIATION) ──────
            cr::CMD_EDITOR_FILE_EXPORT_HTML => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Export HTML requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let exported = self.export_active_document(
                    crate::rich_editor::save::export::ExportFormat::HtmlReferenceLinked,
                );
                ctx.request_repaint();
                exported
            }
            cr::CMD_EDITOR_FILE_EXPORT_MD => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Export Markdown requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let exported = self.export_active_document(
                    crate::rich_editor::save::export::ExportFormat::Markdown,
                );
                ctx.request_repaint();
                exported
            }
            cr::CMD_EDITOR_FILE_EXPORT_TXT => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Export Text requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let exported = self.export_active_document(
                    crate::rich_editor::save::export::ExportFormat::PlainText,
                );
                ctx.request_repaint();
                exported
            }
            cr::CMD_EDITOR_FILE_EXPORT_JSON => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Rich) {
                    tracing::info!(
                        "editor Export JSON requires an active rich editor document target; no-op"
                    );
                    return false;
                }
                let exported = self.export_active_document(
                    crate::rich_editor::save::export::ExportFormat::ProseMirrorJson,
                );
                ctx.request_repaint();
                exported
            }
            // ── GO code-navigation -> the MOUNTED code panel's own dispatch entry (MT-069 REMEDIATION) ──
            // Each routes to `CodeEditorPanel::dispatch_action` — the SAME arm the F8/Shift+F8/Alt+Left/
            // Alt+Right/F12/Shift+F12/Ctrl+G/Ctrl+Shift+O keymap chords reach (one nav substrate, no fork).
            cr::CMD_EDITOR_GO_NEXT_DIAGNOSTIC => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel().dispatch_action(
                    crate::code_editor::keymap::CodeEditorAction::GoToNextDiagnostic,
                );
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_PREV_DIAGNOSTIC => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel().dispatch_action(
                    crate::code_editor::keymap::CodeEditorAction::GoToPrevDiagnostic,
                );
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_BACK => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::NavigateBack);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_FORWARD => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::NavigateForward);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_SYMBOL_IN_FILE => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel().dispatch_action(
                    crate::code_editor::keymap::CodeEditorAction::GoToSymbolInFile,
                );
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_TO_DEFINITION => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::GoToDefinition);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_TO_REFERENCES => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::ShowReferences);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_TO_LINE => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                self.active_mounted_code_panel()
                    .dispatch_action(crate::code_editor::keymap::CodeEditorAction::GoToLine);
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_GO_TO_SYMBOL => {
                if self.active_editor_target(ctx) != Some(ActiveEditorTarget::Code) {
                    tracing::info!(
                        "editor command {command_id} requires an active code editor target; no-op"
                    );
                    return false;
                }
                // Workspace-wide symbol search: the MT-030 global quick switcher IS the workspace
                // search surface (Ctrl+T semantics) — one global search substrate, no second palette.
                self.open_quick_switcher();
                ctx.request_repaint();
                true
            }
            cr::CMD_EDITOR_FILE_NEW => self.open_new_note(),
            // ── Command Palette / Quick Switcher -> the ONE WP-011 palette / switcher (no second one) ──
            cr::CMD_WORKBENCH_SHOW_COMMANDS => {
                self.open_command_palette();
                true
            }
            cr::CMD_WORKBENCH_QUICK_OPEN => {
                self.open_quick_switcher();
                true
            }
            other => {
                tracing::warn!("editor command {other} unrecognized; no-op");
                false
            }
        }
    }

    /// WP-KERNEL-012 MT-069: invoke the MT-020 editor save path for a menu/palette FILE > Save / Save As /
    /// Export dispatch. Reaches the REAL [`crate::rich_editor::save::save_manager::SaveManager`] save entry
    /// on the mounted document pane (the `request_save` -> `SaveState::Saving` transition + the
    /// `PUT /knowledge/documents/{id}/save` backend call the rich editor's own Ctrl+S reaches), NOT a
    /// shell-local write. If the mounted rich pane has no save context yet (the mount's `wire_if_needed`
    /// installs embed + wikilink context but not save context), this installs one from the live bound
    /// session runtime first (the MT-020 carried-forward host-mount wiring this menu dispatch completes for
    /// the Save path), so the menu Save reaches a real SaveManager rather than a typed-carry marker. Returns
    /// `true` when the SaveManager save entry was reached, `false` when no runtime is bound (a headless
    /// current-thread shell with no runtime — the honest "save not yet wireable" path; the leaf is still
    /// enabled because an editor pane is present, and the code-pane channel still carries the intent).
    fn invoke_editor_save(&mut self) -> bool {
        self.save_note_view(self.active_note_view())
    }

    fn save_note_view(&mut self, view: Option<RichDocumentViewKey>) -> bool {
        let route = self.note_loads.save_route(
            view.as_ref(),
            crate::editor_pane_factories::is_new_note_id,
            |id| {
                self.editor_mounts.rich_documents.states_for_content_id(id).into_iter().find_map(|rich| {
                    let state = rich.lock().unwrap_or_else(|p| p.into_inner());
                    state.save.as_ref().map(|save| save.doc_version)
                        .or_else(|| state.properties.as_ref().map(|props| props.doc_metadata.doc_version))
                })
            },
        );
        let (active_pane_id, active_doc_id, active_doc_version_hint) = match route {
            notes::SaveRoute::FirstSave(first) => return self.request_first_save(first.cloned()),
            notes::SaveRoute::Publish { view: (pane, doc), version_hint } => {
                (pane.clone(), doc.clone(), version_hint)
            }
        };
        self.editor_mounts
            .rich_documents
            .publish_view_to_canonical(&active_doc_id, &active_pane_id);
        let rich = self
            .editor_mounts
            .rich_documents
            .canonical_state_for_document(&active_doc_id)
            .unwrap_or_else(|| self.rich_state_of(view));
        let mut state = match rich.lock() {
            Ok(s) => s,
            Err(p) => p.into_inner(),
        };
        use handshake_app_state_document_lifecycle::notes::{SaveAction, save_plan};

        let plan = save_plan(
            &active_doc_id,
            active_doc_version_hint,
            state.save.as_ref().map(|save| (save.document_id(), save.doc_version)),
            state.draft.as_ref().map(|draft| draft.document_id()),
        );
        if plan.clear_managers {
            state.save = None;
            state.draft = None;
        }
        match plan.action {
            SaveAction::NotLoaded => {
                tracing::debug!(
                    document_id = ?active_doc_id,
                    "editor Save skipped: active Notes document is not loaded yet"
                );
                return false;
            }
            SaveAction::InstallThenRequest(version) => {
                let Ok(base_content) = state.with_document(
                    crate::rich_editor::document_model::doc_json::to_content_json_value,
                ) else {
                    return false;
                };
                if !self.install_note_save_managers(&mut state, &active_doc_id, version, &base_content) {
                    return false;
                }
            }
            SaveAction::Request => {}
        }
        // Reach the REAL SaveManager save entry (request_save -> SaveState::Saving + backend PUT).
        state.request_save_for_host()
    }

    /// Give a note its save and draft managers for the document `document_id`, whose stored text is
    /// `base_content`. Uses the live bound runtime + active workspace so the SaveManager spawns the real
    /// backend call off the frame thread (HBR-QUIET). `false` when the note cannot be saved now.
    fn install_note_save_managers(
        &self,
        state: &mut RichEditorState,
        document_id: &str,
        doc_version: u64,
        base_content: &serde_json::Value,
    ) -> bool {
        let Some(rt) = self.runtime_handle.clone() else {
            // No runtime bound (headless current-thread shell): the save path is not wireable this run.
            tracing::debug!("editor Save: no runtime bound; MT-020 save context not installed");
            return false;
        };
        let owner = state.document_owner();
        if owner.bind_context(
            &self.active_project_id,
            document_id,
            &self.rich_doc_base_url,
            Some(&rt),
            self.local_account.context().cloned(),
        ).is_err() {
            return false;
        }
        let mut save = crate::rich_editor::save::save_manager::SaveManager::new(
            Arc::new(
                crate::backend_client::RichDocSaveBackend::new_with_actor(
                    self.rich_doc_base_url.clone(),
                    self.native_editor_participant_actor_id.clone(),
                )
                .with_authenticated_context(self.local_account.context().cloned()),
            ),
            Some(rt.clone()),
            document_id.to_owned(),
            doc_version,
        );
        save.set_workspace_id(self.active_project_id.clone());
        let mut draft = crate::rich_editor::save::draft_manager::DraftManager::new(
            Arc::new(
                crate::backend_client::RichDocDraftBackend::new(self.rich_doc_base_url.clone())
                    .with_authenticated_context(self.local_account.context().cloned()),
            ),
            Some(rt),
            document_id.to_owned(),
            doc_version,
            base_content,
        );
        let admitted = owner.with_save_gate(|gate| {
            if !save.bind_owner(gate) || !draft.bind_owner(gate) {
                return None;
            }
            let mount_load = draft.prepare_check_on_mount(gate);
            state.save = Some(save);
            state.draft = Some(draft);
            Some(mount_load)
        });
        let Some(mount_load) = admitted else { return false };
        if let Some(attempt) = mount_load {
            crate::rich_editor::save::draft_manager::DraftManager::launch_mount_load(attempt);
        }
        true
    }

    /// MT-099: the active Notes tab's authoritative document id, if the current active pane is a
    /// `LoomWikiPage` tab with a non-empty `content_id`.
    fn active_rich_document_id(&self) -> Option<String> {
        self.active_rich_document_binding()
            .map(|(_, document_id)| document_id)
    }

    /// Exact mounted Notes view identity. Document identity alone is insufficient when the same note
    /// is open in two split panes because selection, scroll, popup, undo, and load lifecycle are per view.
    fn handpick_notes_context_is_current(&self) -> bool {
        self.handpick_header.matches_context(&self.active_project_id,
            self.local_account.context(), &self.rich_doc_base_url)
    }

    fn focused_handpick_note_binding(&self) -> Option<RichDocumentViewKey> {
        self.handpick_notes_context_is_current()
            .then(|| self.handpick_header.focused_note_binding()).flatten()
    }

    fn active_rich_document_binding(&self) -> Option<RichDocumentViewKey> {
        self.active_note_view().filter(|(_, id)| !crate::editor_pane_factories::is_new_note_id(id))
    }

    /// The active Notes view, a new note included.
    fn active_note_view(&self) -> Option<RichDocumentViewKey> {
        self.focused_handpick_note_binding()
            .or_else(|| self.note_view_in(&self.front_pane()?))
    }

    /// The Notes view `pane_id` shows, unless it shows the start note or no note.
    fn note_view_in(&self, pane_id: &PaneId) -> Option<RichDocumentViewKey> {
        if let Some(binding) = self.focused_handpick_note_binding()
            .filter(|(view, _)| view == pane_id.as_ref()) {
            return Some(binding);
        }
        let tab = self.tab_bar_states.get(pane_id)?.active()?;
        if !matches!(tab.pane_type, PaneType::LoomWikiPage) {
            return None;
        }
        let document_id = tab
            .content_id
            .as_ref()
            .filter(|id| !id.trim().is_empty())
            .cloned()?;
        Some((pane_id.to_string(), document_id))
    }

    /// Every currently visible Notes view (the active tab of each layout pane), in stable pane order.
    /// The focused view is moved to the front only after deterministic namespace/document-authority
    /// preparation, so load priority can follow focus without changing canonical identity.
    fn visible_rich_document_bindings(&self) -> Vec<RichDocumentViewKey> {
        let mut bindings: Vec<RichDocumentViewKey> = self
            .tab_bar_states
            .iter()
            .filter_map(|(pane_id, bar)| {
                let tab = bar.active()?;
                if !matches!(tab.pane_type, PaneType::LoomWikiPage) {
                    return None;
                }
                let document_id = tab
                    .content_id
                    .as_ref()
                    .filter(|id| !id.trim().is_empty())?
                    .clone();
                Some((pane_id.to_string(), document_id))
            })
            .collect();
        if self.handpick_notes_context_is_current() {
            bindings.extend(self.handpick_header.visible_note_binding());
        }
        bindings.sort();
        bindings.dedup();
        let mut start_note_panes: Vec<String> = self
            .tab_bar_states
            .iter()
            .filter(|(_, bar)| {
                bar.active().is_some_and(|tab| {
                    matches!(tab.pane_type, PaneType::LoomWikiPage)
                        && tab.content_id.as_deref().is_none_or(|id| id.trim().is_empty())
                })
            })
            .map(|(pane_id, _)| pane_id.to_string())
            .collect();
        start_note_panes.sort();
        self.editor_mounts.rich_documents.prepare_visible_views(
            &bindings,
            &start_note_panes,
            self.front_pane().as_deref(),
        );
        bindings.retain(|(_, id)| !crate::editor_pane_factories::is_new_note_id(id));
        if let Some(active) = self.active_rich_document_binding() {
            if let Some(index) = bindings.iter().position(|binding| binding == &active) {
                let active = bindings.remove(index);
                bindings.insert(0, active);
            }
        }
        bindings
    }

    fn retained_rich_document_views(&self, document_id: &str) -> Vec<String> {
        let mut remaining: Vec<_> = self.tab_bar_states.iter().filter_map(|(id, bar)| {
            bar.tabs.iter().any(|tab| matches!(tab.pane_type, PaneType::LoomWikiPage)
                && tab.content_id.as_deref() == Some(document_id)).then(|| id.to_string())
        }).collect();
        if self.handpick_notes_context_is_current() {
            remaining.extend(self.handpick_header.retained_note_bindings().into_iter()
                .filter_map(|(view, document)| (document == document_id).then_some(view)));
        }
        remaining.sort();
        remaining.dedup();
        remaining
    }

    fn rich_state_for_document(&self, document_id: Option<&str>) -> Arc<Mutex<RichEditorState>> {
        let active_pane = document_id.and_then(|document_id| {
            self.active_rich_document_binding()
                .filter(|(_, active_document_id)| active_document_id == document_id)
                .map(|(pane_id, _)| pane_id)
        });
        match (document_id, active_pane) {
            (Some(document_id), Some(pane_id)) => self
                .editor_mounts
                .rich_documents
                .state_for_view(Some(document_id), &pane_id),
            _ => self
                .editor_mounts
                .rich_documents
                .state_for_content_id(document_id),
        }
    }

    fn active_rich_state(&self) -> Arc<Mutex<RichEditorState>> {
        self.rich_state_of(self.active_note_view())
    }

    fn rich_state_of(&self, view: Option<RichDocumentViewKey>) -> Arc<Mutex<RichEditorState>> {
        match view {
            Some((pane_id, document_id)) => self
                .editor_mounts
                .rich_documents
                .state_for_view(Some(&document_id), &pane_id),
            None => self.editor_mounts.rich_documents.base_state(),
        }
    }

    fn ensure_rich_document_workspace(&mut self) {
        let NoteEffect::WorkspaceChanged = self.note_loads.update(
            self.frame_counter, NoteEvent::Workspace(&self.active_project_id),
        ) else {
            return;
        };
        self.pending_note_references.clear();
        self.code_saves.note_blocks.bound.clear();
        self.code_saves.note_blocks.saving.clear();
        self.new_notes.clear();
        self.rich_doc_load_cell
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.editor_mounts
            .rich_documents
            .bind_workspace(&self.active_project_id);
    }

    /// Record each pane's active editor document and return panes whose editor identity changed. A
    /// utility tab is intentionally transparent so Relevant Memory can use the retained editor
    /// context; activating a different editor after that utility tab still compares against the last
    /// editor identity and invalidates the old selection.
    fn editor_tab_selection_invalidations(&mut self, workspace_id: &str) -> Vec<PaneId> {
        let active_editors: Vec<(PaneId, PaneType, String)> = self
            .tab_bar_states
            .iter()
            .filter_map(|(pane_id, tab_bar)| {
                let tab = tab_bar.active()?;
                if !matches!(tab.pane_type, PaneType::CodeSymbol | PaneType::LoomWikiPage) {
                    return None;
                }
                let document_id = tab.content_id.as_deref()?.trim();
                (!document_id.is_empty() && !crate::editor_pane_factories::is_new_note_id(document_id)).then(|| {
                    (
                        pane_id.clone(),
                        tab.pane_type.clone(),
                        document_id.to_owned(),
                    )
                })
            })
            .collect();
        let mut invalidations = Vec::new();
        for (pane_id, pane_type, document_id) in active_editors {
            let identity = (workspace_id.to_owned(), pane_type, document_id);
            if self
                .last_editor_document_by_pane
                .insert(pane_id.clone(), identity.clone())
                .is_some_and(|previous| previous != identity)
            {
                invalidations.push(pane_id);
            }
        }
        invalidations
    }

    /// Build the FEMS retrieval key from the mounted active editor itself. Rich-document identity comes
    /// from the active tab; code provenance is a separately bound canonical KnowledgeSource id rather than
    /// the filesystem/path tab key. Cursor position comes from mounted editor state, and selected text only
    /// from a shared selection owned by that same active pane.
    fn active_memory_context(
        &mut self,
        workspace_id: &str,
        shared_selection: &crate::interop::SharedSelection,
    ) -> crate::fems::memory_client::MemoryContext {
        let Some(pane_id) = self.active_pane.as_ref() else {
            return self
                .last_editor_memory_context
                .as_ref()
                .map(|(_, context)| context)
                .filter(|context| context.workspace_id == workspace_id)
                .cloned()
                .unwrap_or_else(|| {
                    crate::fems::memory_client::MemoryContext::for_workspace(workspace_id)
                });
        };
        let Some(tab) = self
            .tab_bar_states
            .get(pane_id)
            .and_then(TabBarState::active)
        else {
            return crate::fems::memory_client::MemoryContext::for_workspace(workspace_id);
        };
        if !matches!(tab.pane_type, PaneType::CodeSymbol | PaneType::LoomWikiPage) {
            return self
                .last_editor_memory_context
                .as_ref()
                .map(|(_, context)| context)
                .filter(|context| context.workspace_id == workspace_id)
                .cloned()
                .unwrap_or_else(|| {
                    crate::fems::memory_client::MemoryContext::for_workspace(workspace_id)
                });
        }
        let pane_id = pane_id.clone();
        let document_id = tab
            .content_id
            .as_ref()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty() && !crate::editor_pane_factories::is_new_note_id(id))
            .map(ToOwned::to_owned);
        let selection_text = match shared_selection {
            crate::interop::SharedSelection::TextRange {
                pane_id: selection_pane,
                text,
                ..
            } if selection_pane == &pane_id && !text.is_empty() => Some(text.clone()),
            _ => None,
        };
        let cursor_byte = match &tab.pane_type {
            PaneType::CodeSymbol if document_id.is_some() => {
                let panel = self
                    .editor_mounts
                    .code_documents
                    .panel_for_content_id(document_id.as_deref());
                Some(panel.cursors().primary().head)
            }
            PaneType::LoomWikiPage if document_id.is_some() => {
                let rich_state = self.rich_state_for_document(document_id.as_deref());
                rich_state
                    .lock()
                    .ok()
                    .and_then(|state| match &state.selection {
                        crate::rich_editor::document_model::Selection::Text { head, .. } => Some(
                            state.with_document(|document| {
                                crate::rich_editor::document_model::absolute_offset(document, head)
                            }).ok()?,
                        ),
                        crate::rich_editor::document_model::Selection::Node { .. } => None,
                    })
            }
            _ => None,
        };
        let context = crate::fems::memory_client::MemoryContext::from_focus(
            workspace_id,
            document_id,
            selection_text,
            cursor_byte,
        );
        self.last_editor_memory_context = Some((pane_id, context.clone()));
        context
    }

    /// WP-KERNEL-012 MT-069 REMEDIATION: run the REAL document export for `format` on the mounted rich
    /// document — `export_document` (the MT-020 export-to-bytes core) then the file-save sink. The four
    /// FILE > Export Document menu items route here with their NAMED format (previously they silently
    /// invoked the plain SaveManager save — the lying-enabled path). It writes through
    /// [`NativeFileSaveSink::spawn`] (the rfd dialog on a dedicated thread — HBR-QUIET, user-initiated).
    /// The outcome lands in
    /// `state.pending_file_save` (the SAME pollable slot the rich editor's own export picker fills), so
    /// the export is observable. Returns `true` when export bytes were produced.
    ///
    /// [`NativeFileSaveSink::spawn`]: crate::rich_editor::save::conflict_ui::NativeFileSaveSink::spawn
    fn export_active_document(
        &mut self,
        format: crate::rich_editor::save::export::ExportFormat,
    ) -> bool {
        use crate::rich_editor::save::conflict_ui::{NativeFileSaveSink};
        use crate::rich_editor::save::export::{export_document, AssetByteSource};

        // Refuse to export a document whose authoritative GET has not landed.
        //
        // `state_for_view` deliberately creates a bound document's view BLANK until its load installs
        // (editor_pane_factories.rs:258-263), and the MOUNT honours that with a non-editable loading
        // gate (:1671-1693). This path had no such gate, so FILE > Export on a still-loading document
        // serialized the empty placeholder and wrote it to an operator-CHOSEN path — silently
        // replacing whatever was there with an empty file. That is data loss triggered by a menu
        // click, not a cosmetic issue.
        //
        // Returns false with a typed log, the same honest no-op shape the Export arms already use
        // when there is no active rich target (app.rs:14750-14755).
        if let Some((pane_id, document_id)) = self.active_rich_document_binding() {
            if !self
                .editor_mounts
                .rich_documents
                .is_view_ready(&document_id, &pane_id)
            {
                tracing::info!(
                    document_id = %document_id,
                    pane_id = %pane_id,
                    "editor Export requires a loaded document; the authoritative load has not landed yet; no-op"
                );
                return false;
            }
        }

        let rich = self.active_rich_state();
        let mut state = match rich.lock() {
            Ok(s) => s,
            Err(p) => p.into_inner(),
        };
        let workspace_id = state.embeds.workspace_id.clone();
        let title = state
            .properties
            .as_ref()
            .map(|p| p.doc_metadata.title.clone())
            .unwrap_or_else(|| "document".to_owned());
        // No wired asset resolver on this path (same as the picker path): HTML reference-linked media
        // URLs are built from the backend base; self-contained is not offered by the menu items.
        let assets = AssetByteSource::new();
        let Ok(document) = state.with_document(Clone::clone) else {
            return false;
        };
        match export_document(
            &document,
            format,
            &workspace_id,
            crate::backend_client::BACKEND_BASE_URL,
            &title,
            &assets,
        ) {
            Ok(output) => {
                state.pending_file_save = Some(NativeFileSaveSink::spawn(&output));
                true
            }
            Err(err) => {
                tracing::warn!("MT-069 export ({format:?}) failed: {err}");
                false
            }
        }
    }

    /// WP-KERNEL-012 MT-009 REMEDIATION: the shell open-diff route — construct a REAL two-way
    /// [`DiffEditorPanel`](crate::code_editor::DiffEditorPanel) from `left`/`right` into the mounted
    /// `diff_slot` (the SAME slot the registered `DiffMergePaneMount` renders) and open the Diff/Merge
    /// pane on the active pane. Previously `diff_slot` was never populated, so the pane was a permanent
    /// empty state. Returns `true` when the pane opened.
    pub fn open_diff(
        &mut self,
        left: crate::code_editor::TextBuffer,
        right: crate::code_editor::TextBuffer,
        extension: &str,
    ) -> bool {
        let panel = std::sync::Arc::new(crate::code_editor::DiffEditorPanel::diff(
            left, right, extension,
        ));
        self.install_diff_panel(panel)
    }

    /// WP-KERNEL-012 MT-009 REMEDIATION: the shell open-merge route — construct a REAL three-way merge
    /// [`DiffEditorPanel`](crate::code_editor::DiffEditorPanel) (base/local/remote, per-conflict accept
    /// controls) into the mounted `diff_slot` and open the Diff/Merge pane.
    pub fn open_merge(
        &mut self,
        base: crate::code_editor::TextBuffer,
        local: crate::code_editor::TextBuffer,
        remote: crate::code_editor::TextBuffer,
        extension: &str,
    ) -> bool {
        let panel = std::sync::Arc::new(crate::code_editor::DiffEditorPanel::merge(
            base, local, remote, extension,
        ));
        self.install_diff_panel(panel)
    }

    /// Install a constructed diff/merge panel into the mounted `diff_slot` and open the pane.
    fn install_diff_panel(
        &mut self,
        panel: std::sync::Arc<crate::code_editor::DiffEditorPanel>,
    ) -> bool {
        if let Ok(mut slot) = self.editor_mounts.secondary.diff_slot.lock() {
            *slot = Some(panel);
        }
        self.open_content_on_active_pane(
            crate::editor_pane_factories::placeholder_pane_type(
                crate::editor_pane_factories::DIFF_MERGE_PANE_LABEL,
            ),
            None,
        )
    }

    /// Clear the mounted diff/merge slot so the registered Diff/Merge pane renders its honest empty state
    /// instead of a stale conflict diff from a previous open.
    fn clear_diff_panel(&self) {
        if let Ok(mut slot) = self.editor_mounts.secondary.diff_slot.lock() {
            *slot = None;
        }
    }

    /// WP-KERNEL-012 MT-009 REMEDIATION: when the mounted rich document's SaveManager sits in a save
    /// CONFLICT, build the REAL server-vs-local diff into `diff_slot` (deterministic pretty-JSON
    /// projections of the two content trees — the two real buffers the shell holds; base is unknown to
    /// the save protocol, so this is the honest TWO-way diff, not a fabricated three-way). Returns
    /// `true` when a conflict diff was installed; `false` after clearing the mounted diff slot when no
    /// conflict is open.
    ///
    /// WP-KERNEL-012 wave-6 (S6 item 2): the conflict DIALOG's own "Open merge" button
    /// (`conflict-open-merge`, in `rich_editor/save/conflict_ui.rs`) now reaches this route: the button
    /// raises an egui-memory request, and [`drive_editor_mounts`](Self::drive_editor_mounts) drains it
    /// each frame and calls this, so the dialog's Open-merge and the palette `View: Diff / Merge` open the
    /// SAME real server-vs-local diff. (A `ConflictOutcome::OpenMerge` enum variant would force a match arm
    /// in the rich pane host, which is out of this lane — the memory signal keeps the wiring in-lane.)
    fn open_diff_from_save_conflict(&mut self) -> bool {
        use crate::rich_editor::save::save_manager::SaveState;
        use handshake_app_state_document_lifecycle::notes::{ConflictInput, DiffEffect, conflict_diff};

        let (server_text, local_text) = {
            let rich_state = self.active_rich_state();
            let state = rich_state.lock().unwrap_or_else(|p| p.into_inner());
            let input = match state.save.as_ref().map(|save| &save.state) {
                Some(SaveState::Conflict { server, local_content }) => ConflictInput::Conflict {
                    server: server.content_json.as_ref(),
                    local: local_content,
                },
                Some(SaveState::ConfirmKeepYours { server, local_content }) => ConflictInput::ConfirmKeepYours {
                    server: server.content_json.as_ref(),
                    local: local_content,
                },
                _ => ConflictInput::OtherOrAbsent,
            };
            match conflict_diff(input, &serde_json::Value::Null) {
                DiffEffect::Clear => {
                    self.clear_diff_panel();
                    return false;
                }
                DiffEffect::Open { server, local } => (
                    serde_json::to_string_pretty(server).unwrap_or_else(|_| "null".to_owned()),
                    serde_json::to_string_pretty(local).unwrap_or_default(),
                ),
            }
        };
        let server = crate::code_editor::TextBuffer::new(&server_text);
        let local = crate::code_editor::TextBuffer::new(&local_text);
        self.open_diff(server, local, "json")
    }

    /// Invalidate one exact split-pane Notes view without disturbing another ready/dirty view of the
    /// same document. Ordinary open/reopen and Retry always use this path.
    fn invalidate_rich_document_view_load(&mut self, pane_id: &str, document_id: &str) {
        self.pending_note_references.remove(&(pane_id.to_owned(), document_id.to_owned()));
        let store = &self.editor_mounts.rich_documents;
        if store.is_view_ready(document_id, pane_id) {
            let view = store.state_for_view(Some(document_id), pane_id);
            let mut view = view.lock().unwrap_or_else(|error| error.into_inner());
            view.draft_reopen_context = view.document_owner().current_context().ok();
        }
        let key = (pane_id.to_owned(), document_id.to_owned());
        if let NoteEffect::Reload(view) = self.note_loads.update(self.frame_counter, NoteEvent::Reopen(&key)) {
            self.editor_mounts.rich_documents.mark_view_loading(document_id, pane_id);
            if let Ok(mut slot) = self.rich_doc_load_cell.lock() {
                slot.retain(|(request, _, _)| request.view() != &view);
            }
            // Recompute visibility on the next live frame, including a retry after this frame's GET.
            if let Some(ctx) = &self.frame_ctx {
                ctx.request_repaint();
            }
        }
    }

    fn clear_rich_document_context_if_mismatch(&self, pane_id: &str, expected_document_id: &str) {
        let rich_state = self
            .editor_mounts
            .rich_documents
            .state_for_view(Some(expected_document_id), pane_id);
        let mut state = rich_state.lock().unwrap_or_else(|p| p.into_inner());
        let save_mismatch = state
            .save
            .as_ref()
            .map(|save| save.document_id() != expected_document_id)
            .unwrap_or(false);
        let draft_mismatch = state
            .draft
            .as_ref()
            .map(|draft| draft.document_id() != expected_document_id)
            .unwrap_or(false);
        let properties_mismatch = state
            .properties
            .as_ref()
            .map(|props| props.doc_metadata.rich_document_id != expected_document_id)
            .unwrap_or(false);
        if save_mismatch || draft_mismatch || properties_mismatch {
            state.save = None;
            state.draft = None;
            state.clear_properties_context();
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

    /// The outline has a pane of its own beside the note, with a tab like every other pane: a pane
    /// without one cannot be saved with the layout.
    fn open_outline(&mut self) {
        let outline = PaneId::from(crate::pane_registry::OUTLINE_PANE_ID);
        let kind = crate::editor_pane_factories::placeholder_pane_type(
            crate::editor_pane_factories::OUTLINE_PANE_LABEL,
        );
        let shown = self.tab_bar_states.get(&outline)
            .and_then(|bar| bar.tabs.iter().find(|tab| tab.pane_type == kind))
            .map(|tab| tab.content_id.clone());
        let document = match self.active_rich_document_binding() {
            Some((pane, document)) => {
                self.editor_mounts.rich_documents.set_active_view(Some(&document), Some(&pane));
                Some(document)
            }
            None => shown.clone().flatten(),
        };
        if shown.as_ref() != Some(&document) {
            *self.editor_mounts.secondary.outline_panel.lock().unwrap_or_else(|p| p.into_inner()) =
                crate::rich_editor::outline_panel::OutlinePanel::new();
        }
        let bar = self.tab_bar_states.entry(outline.clone())
            .or_insert_with(|| TabBarState::new(outline.clone(), Vec::new()));
        bar.active_index = match bar.tabs.iter().position(|tab| tab.pane_type == kind) {
            Some(index) => index,
            None => {
                bar.tabs.push(TabState::new(kind));
                bar.tabs.len() - 1
            }
        };
        bar.tabs[bar.active_index].content_id = document.clone();
        let mut registry = self.pane_registry.lock().unwrap_or_else(|p| p.into_inner());
        if registry.get(&outline).is_none() {
            crate::pane_registry::register_outline_pane(&mut registry, self.active_project_id.clone(), document);
        }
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

    /// MT-099: drive the active Notes document GET lifecycle. Network work runs on the app runtime and
    /// delivers into `rich_doc_load_cell`; this frame path only drains a completed result and starts at
    /// most one missing load.
    fn drive_rich_document_load(&mut self, ctx: &egui::Context) {
        let visible_bindings = self.visible_rich_document_bindings();
        if self.capturing_snapshot {
            return;
        }

        let delivered: Vec<RichDocumentLoadResult> = self
            .rich_doc_load_cell
            .lock()
            .ok()
            .map(|mut slot| slot.drain(..).collect())
            .unwrap_or_default();
        let now = ctx.cumulative_frame_nr();
        let mut damaged = false;
        for (request, token, result) in delivered {
            let effect = self.note_loads.update(now, NoteEvent::Delivery {
                request,
                active_workspace: &self.active_project_id,
                token: notes::TokenIdentity {
                    pane: token.pane_id(),
                    document: token.document_id(),
                    generation: token.dispatch_generation(),
                },
                returned_id: result.as_ref().map(|doc| doc.document_id.as_str()).map_err(|message| message.clone()),
            });
            match (effect, result) {
                (NoteEffect::AdmitFailure(rejection), _) => {
                    match self.admit_rich_document_load_failure(token, rejection) {
                        Ok(admitted) => damaged |= admitted,
                        Err(message) => tracing::warn!(%message, "Notes load failure admission rejected"),
                    }
                }
                (NoteEffect::TryInstall(installation), Ok(doc)) => {
                    let pane_id = token.pane_id().to_owned();
                    match self.apply_loaded_rich_document_to_view_with_token(doc, &pane_id, token, installation) {
                        Ok(installed) => damaged |= installed,
                        Err(message) => {
                            tracing::warn!(%message, "Notes document load failed after fenced admission");
                            damaged = true;
                        }
                    }
                }
                _ => {}
            }
        }

        let views: Vec<_> = visible_bindings.iter().map(|view| notes::Visible {
            view,
            restoring: self.layout_restore.asks_for_note(&view.1),
            ready: self.editor_mounts.rich_documents.is_view_ready(&view.1, &view.0),
        }).collect();
        let visible = self.note_loads.update(now, NoteEvent::Visible { views: &views, snapshot: false });
        let runtime = self.runtime_handle.clone();
        let effect = match visible {
            NoteEffect::Prepare(preparation) => {
                let (pane, document) = preparation.view();
                self.clear_rich_document_context_if_mismatch(pane, document);
                self.note_loads.update(now, NoteEvent::Prepared {
                    preparation,
                    runtime_bound: runtime.is_some(),
                })
            }
            effect => effect,
        };
        let wake = damaged || effect.needs_next_visible();
        if wake {
            ctx.request_repaint();
        }
        let (request, runtime) = match (effect, runtime) {
            (NoteEffect::Begin { request, .. }, Some(runtime)) => (request, runtime),
            (NoteEffect::NoRuntime { view: (pane_id, document_id), failure, .. }, _) => {
                if self.observed.graph_action.is_pending()
                    && self.observed.graph_action.progress.raw_block_id.as_deref() == Some(document_id.as_str())
                {
                    self.observed.graph_action.complete_failed(
                        failure.message,
                        serde_json::json!({
                            "requested_raw_block_id": document_id,
                            "active_pane_id": pane_id,
                            "rich_document_load_generation": failure.generation,
                        }).to_string(),
                    );
                }
                return;
            }
            _ => return,
        };
        let (pane_id, document_id) = request.view().clone();
        let load_generation = request.generation();
        if self.observed.graph_action.is_pending()
            && self.observed.graph_action.progress.raw_block_id.as_deref()
                == Some(document_id.as_str())
            && self
                .observed.graph_action.semantic()
                .and_then(|semantic| serde_json::from_str::<serde_json::Value>(semantic).ok())
                .and_then(|semantic| semantic["source_pane_id"].as_str().map(ToOwned::to_owned))
                .as_deref()
                == Some(pane_id.as_str())
        {
            self.observed.graph_action.progress.rich_load_generation = Some(load_generation);
        }
        let token = match self.begin_rich_document_view_load(&document_id, &pane_id, load_generation) {
            Ok(token) => token,
            Err(message) => {
                let failure = self.note_loads.update(now, NoteEvent::BeginFailed { request, message });
                if !wake && matches!(failure, NoteEffect::Damage(_)) {
                    ctx.request_repaint();
                }
                return;
            }
        };
        let base_url = self.rich_doc_base_url.clone();
        let cell = Arc::clone(&self.rich_doc_load_cell);
        let repaint = ctx.clone();
        let client_runtime = runtime.clone();
        let account = self.local_account.context().cloned();
        runtime.spawn(async move {
            let client = backend_client::RichDocClient::new(base_url, client_runtime)
                .with_authenticated_context(account);
            let loaded = client
                .load_document(&document_id)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((request, token, loaded));
            }
            repaint.request_repaint();
        });
    }

    /// Render the latched Notes load failure without foregrounding an OS window. The error and Retry
    /// button have stable AccessKit ids so an operator or Argus client can inspect and activate the
    /// exact failed request. Retry invalidates that generation; the next frame dispatches one new GET.
    fn show_rich_document_load_failure(&mut self, ctx: &egui::Context) {
        let Some(view_key) = self.active_rich_document_binding() else {
            return;
        };
        let Some(failure) = self
            .note_loads
            .load(&view_key)
            .and_then(|load| load.failure.clone())
        else {
            return;
        };

        let mut retry = false;
        let palette = self.current_theme.palette();
        centred(ctx, egui::Window::new("Notes document load failed"))
            .id(egui::Id::new("notes-document-load-failure-window"))
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                let status_message = format!(
                    "Could not load {}: {}",
                    failure.document_id, failure.message
                );
                let status = ui.colored_label(palette.error_text, status_message.clone());
                ui.ctx().accesskit_node_builder(status.id, |node| {
                    node.set_author_id(NOTES_LOAD_ERROR_AUTHOR_ID.to_owned());
                    node.set_label(status_message.clone());
                });
                let retry_response = ui.button("Retry");
                ui.ctx().accesskit_node_builder(retry_response.id, |node| {
                    node.set_author_id(NOTES_LOAD_RETRY_AUTHOR_ID.to_owned());
                });
                retry = retry_response.clicked();
            });

        if retry {
            self.invalidate_rich_document_view_load(&view_key.0, &failure.document_id);
        }
    }

    fn admit_rich_document_load_failure(
        &mut self,
        token: crate::rich_editor::document_owner::RichDocumentLoadToken,
        rejection: notes::Rejection,
    ) -> Result<bool, String> {
        let view = (token.pane_id().to_owned(), token.document_id().to_owned());
        let loads = &mut self.note_loads;
        let pending = &mut self.pending_note_references;
        let status = &mut self.quick_switcher_nav_status;
        let now = self.frame_counter;
        self.editor_mounts.rich_documents.try_admit_load_failure(token, |_state, _gate| {
            if pending.remove(&view).is_some() {
                *status = Some(rejection.message().to_owned());
            }
            loads.update(now, NoteEvent::FailureAdmitted(rejection))
        }).map(|effect| matches!(effect, Some(NoteEffect::Damage(notes::Damage::Failed))))
            .map_err(|error| error.to_string())
    }

    fn begin_rich_document_view_load(
        &self,
        document_id: &str,
        pane_id: &str,
        generation: u64,
    ) -> Result<crate::rich_editor::document_owner::RichDocumentLoadToken, String> {
        let state = self.editor_mounts.rich_documents.state_for_view(Some(document_id), pane_id);
        let owner = {
            let mut state = state.lock().map_err(|error| error.to_string())?;
            state.bind_authenticated_context(self.local_account.context().cloned(), &self.rich_doc_base_url);
            state.document_owner()
        };
        owner.bind_context(
            &self.active_project_id,
            document_id,
            &self.rich_doc_base_url,
            self.runtime_handle.as_ref(),
            self.local_account.context().cloned(),
        ).map_err(|error| error.to_string())?;
        self.editor_mounts.rich_documents.begin_load(document_id, pane_id, generation)
            .ok_or_else(|| "Notes document load rejected: owner or view is no longer current.".to_owned())
    }

    fn apply_loaded_rich_document_to_view(
        &mut self,
        doc: backend_client::RichDocBody,
        pane_id: &str,
    ) -> Result<(), String> {
        let view = (pane_id.to_owned(), doc.document_id.clone());
        let now = self.frame_counter;
        let NoteEffect::BeginDirect(request) = self.note_loads.update(now, NoteEvent::Direct(&view)) else {
            return Err("Notes document load rejected: stale owner or view.".to_owned());
        };
        let token = self.begin_rich_document_view_load(&doc.document_id, pane_id, request.generation())?;
        let NoteEffect::TryInstall(installation) = self.note_loads.update(now, NoteEvent::Delivery {
            request,
            active_workspace: &self.active_project_id,
            token: notes::TokenIdentity {
                pane: token.pane_id(),
                document: token.document_id(),
                generation: token.dispatch_generation(),
            },
            returned_id: Ok(&doc.document_id),
        }) else {
            return Err("Notes document load rejected: stale owner or view.".to_owned());
        };
        match self.apply_loaded_rich_document_to_view_with_token(doc, pane_id, token, installation)? {
            true => Ok(()),
            false => Err("Notes document load rejected: stale owner or view.".to_owned()),
        }
    }

    fn apply_loaded_rich_document_to_view_with_token(
        &mut self,
        doc: backend_client::RichDocBody,
        pane_id: &str,
        token: crate::rich_editor::document_owner::RichDocumentLoadToken,
        installation: notes::Installation,
    ) -> Result<bool, String> {
        let runtime = match self.runtime_handle.clone() {
            Some(runtime) => runtime,
            None => {
                let message = "Notes document load blocked: no runtime handle is bound.".to_owned();
                return match self.admit_rich_document_load_failure(token, installation.reject(message.clone()))? {
                    true => Err(message),
                    false => Ok(false),
                };
            }
        };
        let document_id = doc.document_id.clone();
        let document_is_active = self
            .active_rich_document_binding()
            .is_some_and(|(_, active_document_id)| active_document_id == document_id);

        let parsed = match crate::rich_editor::document_model::doc_json::from_json_value(&doc.content_json) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = error.to_string();
                return match self.admit_rich_document_load_failure(token, installation.reject(message.clone()))? {
                    true => Err(message),
                    false => Ok(false),
                };
            }
        };
        let reference_target = self.pending_note_references.get(&(pane_id.to_owned(), document_id.clone()))
            .map(|pending| pending.validate_loaded(&doc, &parsed));
        let parsed = crate::rich_editor::document_owner::editable_document(parsed);
        let base_content =
            crate::rich_editor::document_model::doc_json::to_content_json_value(&parsed);
        let mut save = crate::rich_editor::save::save_manager::SaveManager::new(
            Arc::new(crate::backend_client::RichDocSaveBackend::new_with_actor(
                self.rich_doc_base_url.clone(),
                self.native_editor_participant_actor_id.clone(),
            ).with_authenticated_context(self.local_account.context().cloned())),
            Some(runtime.clone()),
            document_id.clone(),
            doc.doc_version,
        );
        save.set_workspace_id(self.active_project_id.clone());
        let mut draft = crate::rich_editor::save::draft_manager::DraftManager::new(
            Arc::new(crate::backend_client::RichDocDraftBackend::new(self.rich_doc_base_url.clone())
                .with_authenticated_context(self.local_account.context().cloned())),
            Some(runtime.clone()),
            document_id.clone(),
            doc.doc_version,
            &base_content,
        );
        let now = self.frame_counter;
        let loads = &mut self.note_loads;
        let installed = self.editor_mounts.rich_documents.try_install_loaded_document(
            token,
            parsed,
            doc.doc_version,
            |state, gate, disposition| {
                let mut draft_load = None;
                if matches!(disposition, crate::rich_editor::document_owner::DocumentLoadDisposition::Initialized) {
                    if !save.bind_owner(gate) || !draft.bind_owner(gate) {
                        let rejection = installation.reject(
                            "Notes document load rejected: manager owner binding differs.".to_owned(),
                        );
                        let _ = loads.update(now, NoteEvent::FailureAdmitted(rejection));
                        return Err(crate::rich_editor::document_owner::DocumentOwnerError::InitializationRejected);
                    }
                    state.selection = crate::rich_editor::document_model::selection::Selection::caret(
                        crate::rich_editor::document_model::position::DocPosition::new(vec![0, 0], 0),
                    );
                    state.pending_events.clear();
                    state.find_replace = None;
                    draft_load = draft.prepare_check_on_mount(gate);
                    state.save = Some(save);
                    state.draft = Some(draft);
                }
                state.set_embed_context(self.active_project_id.clone(), runtime.clone());
                state.set_properties_context(
                    crate::rich_editor::properties::metadata_client::DocMetadata::from(&doc),
                    runtime.clone(),
                );
                let resolver_seed = state.prepare_wikilink_context_with_base_url(
                    self.active_project_id.clone(),
                    document_id.clone(),
                    runtime.clone(),
                    self.rich_doc_base_url.clone(),
                );
                let canonical_content =
                    crate::rich_editor::document_model::doc_json::to_content_json_value(gate.document());
                Ok::<_, crate::rich_editor::document_owner::DocumentOwnerError>((
                    gate.known_server_version(), canonical_content, draft_load, resolver_seed,
                    state.draft_reopen_context.take(), installation,
                ))
            },
        ).map_err(|error| error.to_string())?;
        let Some(installed) = installed else { return Ok(false) };
        let (doc_version, canonical_content, draft_load, resolver_seed, reopen_context, installation) = installed;
        if let Some(expected) = reopen_context {
            if let Some(canonical) = self.editor_mounts.rich_documents.canonical_state_for_document(&document_id) {
                let mut state = canonical.lock().unwrap_or_else(|error| error.into_inner());
                if let Some(draft) = state.draft.as_mut() {
                    draft.queue_reopen_check(expected, doc.doc_version);
                }
            }
        }
        if let Some(attempt) = draft_load {
            crate::rich_editor::save::draft_manager::DraftManager::launch_mount_load(attempt);
        }
        if let Some(seed) = resolver_seed {
            crate::rich_editor::wikilinks::runtime::WikilinkRuntime::launch_resolver_seed(seed);
        }
        // WP-KERNEL-012 MT-062 REMEDIATION: the outgoing-links RESOLVER-INDEX FEED, driven from the
        // document-LOAD path (off the render path — extraction runs once per load, never per frame).
        // Extract every outgoing link from the freshly loaded `content_json`, bind the panel to the
        // document, and force a re-bucket against the live wikilink resolver index (the per-frame feed
        // in `drive_graph_and_canvas_feeds` re-buckets again whenever the index grows, so links resolve
        // once the MT-057 seed enumeration lands).
        let links = crate::rich_editor::wikilinks::outgoing_links_panel::extract_outgoing_links(
            &canonical_content,
        );
        if document_is_active {
            if let Ok(mut panel) = self.editor_mounts.secondary.outgoing_links.lock() {
                panel.active_document_id = Some(document_id.clone());
                panel.active_block_id = None;
                // Seed the panel with the honest UNBUCKETED state (all unresolved) so the pane is never
                // stale-populated from a previous document; the watermark reset below re-buckets on the
                // next feed pass with the live index.
                panel.resolved = Vec::new();
                panel.unresolved = links.clone();
                panel.loading = false;
                panel.error = None;
            }
            self.outgoing_links_raw = links;
            self.outgoing_links_index_watermark = None;
        }
        self.editor_mounts.rich_documents.mark_view_ready(&document_id, pane_id);
        let NoteEffect::FinishReference(completion) = self.note_loads.update(now, NoteEvent::Installed {
            installation,
            known_server_version: doc_version,
        }) else {
            return Ok(false);
        };
        self.finish_note_reference(pane_id, &document_id, reference_target);
        Ok(matches!(
            self.note_loads.update(now, NoteEvent::ReferenceFinished(completion)),
            NoteEffect::Damage(notes::Damage::Ready)
        ))
    }

    /// WP-KERNEL-012 MT-008 REMEDIATION: probe the host PATH for the mounted code document's language
    /// server and install it on the mounted [`CodeEditorPanel`]. Idempotent for the same language; a
    /// language change replaces and drops the old client so a Rust server never receives another
    /// language's document. Never fakes: an absent server records the typed
    /// [`LspAttachState::Absent`] and leaves the panel's graceful disabled client in place.
    fn attach_lsp_for_mounted_code_pane(&mut self) {
        let panel = self.active_mounted_code_panel();
        let language_id = panel.resolved_language().detected.as_str().to_owned();
        self.lsp_attach = self.ensure_lsp_for_language(&language_id);
    }

    fn ensure_lsp_for_language(&mut self, language_id: &str) -> LspAttachState {
        if let Some(state) = self.lsp_attach_by_language.get(language_id) {
            return state.clone();
        }
        let state = match crate::code_editor::lsp_client::discover_lsp_server(language_id) {
            crate::code_editor::lsp_client::LspServerDiscovery::Found(config) => {
                let command = config.command.clone();
                let client =
                    std::sync::Arc::new(crate::code_editor::lsp_client::LspClient::new(config));
                self.editor_mounts
                    .code_documents
                    .install_lsp_client_for_language(language_id, client);
                // A fresh client means any previous doc-sync watermark is stale.
                tracing::info!("MT-008 LSP attach: discovered '{command}' for '{language_id}'");
                LspAttachState::Configured {
                    command,
                    language_id: language_id.to_owned(),
                }
            }
            crate::code_editor::lsp_client::LspServerDiscovery::Absent {
                language_id,
                probed_command,
            } => {
                tracing::info!(
                    "MT-008 LSP attach: no language server on PATH for '{language_id}' \
                     (probed '{probed_command}') — typed absent-state, editor stays on the \
                     graceful disabled LSP path"
                );
                // Ensure a prior language's configured client is dropped instead of remaining attached
                // behind an honest Absent state.
                let client =
                    std::sync::Arc::new(crate::code_editor::lsp_client::LspClient::disabled());
                self.editor_mounts
                    .code_documents
                    .install_lsp_client_for_language(&language_id, client);
                LspAttachState::Absent {
                    language_id,
                    probed_command,
                }
            }
        };
        self.lsp_attach_by_language
            .insert(language_id.to_owned(), state.clone());
        state
    }

    /// WP-KERNEL-012 MT-008 REMEDIATION: the per-frame LSP document-sync pump, called from
    /// [`drive_editor_mounts`](Self::drive_editor_mounts). When a REAL LSP client is attached and the
    /// mounted code pane has a file-backed document (`format_uri`), it pushes:
    /// - `textDocument/didOpen` on document load (first sight of the uri, or a uri change), and
    /// - full-text `textDocument/didChange` when `buffer_version` bumps on the same uri
    ///
    /// onto the runtime (off the UI thread — the notifications are async writes). The watermark advances
    /// EAGERLY (before the spawned write resolves) so one edit never queues duplicate didChanges across
    /// frames; a failed/never-spawned server degrades inside the client (graceful — AC-004). An
    /// in-memory buffer with no file path stays unsynced by design (no uri to name to the server).
    fn drive_lsp_document_sync(&mut self) {
        let Some(rt) = self.runtime_handle.clone() else {
            return;
        };
        let documents = self.editor_mounts.code_documents.document_panels();
        let mut languages = std::collections::BTreeSet::new();
        for (document_id, panel) in &documents {
            if !self.is_code_document_open(document_id) {
                continue;
            }
            languages.insert(panel.resolved_language().detected.as_str().to_owned());
        }
        let retired_languages = self
            .editor_mounts
            .code_documents
            .reconcile_lsp_clients_for_languages(&languages);
        for language_id in retired_languages {
            self.lsp_attach_by_language.remove(&language_id);
            self.lsp_retry_not_before_by_language.remove(&language_id);
        }
        for language_id in &languages {
            self.ensure_lsp_for_language(language_id);
        }
        let now = std::time::Instant::now();
        for (document_id, panel) in documents {
            if !self.is_code_document_open(&document_id) {
                self.lsp_doc_sync.remove(&document_id);
                continue;
            }
            let language_id = panel.resolved_language().detected.as_str().to_owned();
            let Some(state) = self.lsp_attach_by_language.get(&language_id).cloned() else {
                continue;
            };
            if matches!(
                state,
                LspAttachState::NotProbed | LspAttachState::Absent { .. }
            ) {
                continue;
            }
            let client = panel.lsp_client();
            if !client.is_configured() {
                continue;
            }
            let command = match state {
                LspAttachState::Configured { command, .. }
                | LspAttachState::Initializing { command, .. }
                | LspAttachState::Attached { command, .. }
                | LspAttachState::Restarting { command, .. } => command,
                _ => continue,
            };
            if client.is_running() {
                self.lsp_retry_not_before_by_language.remove(&language_id);
                self.lsp_attach_by_language.insert(
                    language_id.clone(),
                    LspAttachState::Attached {
                        command,
                        language_id: language_id.clone(),
                    },
                );
            } else if client.is_initializing() {
                self.lsp_attach_by_language.insert(
                    language_id.clone(),
                    LspAttachState::Initializing {
                        command,
                        language_id: language_id.clone(),
                    },
                );
                continue;
            } else if client.start_attempted() {
                self.lsp_attach_by_language.insert(
                    language_id.clone(),
                    LspAttachState::Restarting {
                        command,
                        language_id: language_id.clone(),
                    },
                );
                if self
                    .lsp_retry_not_before_by_language
                    .get(&language_id)
                    .is_some_and(|retry_at| *retry_at > now)
                {
                    continue;
                }
                for (other_id, other_panel) in self.editor_mounts.code_documents.document_panels() {
                    if other_panel.resolved_language().detected.as_str() == language_id {
                        self.lsp_doc_sync.remove(&other_id);
                    }
                }
            }
            self.sync_one_lsp_document(&rt, document_id, panel, now);
        }
        let (_, active_panel) = self.active_code_panel_and_content_id();
        let active_language = active_panel
            .resolved_language()
            .detected
            .as_str()
            .to_owned();
        self.lsp_attach = self
            .lsp_attach_by_language
            .get(&active_language)
            .cloned()
            .unwrap_or(LspAttachState::NotProbed);
    }

    fn sync_one_lsp_document(
        &mut self,
        rt: &tokio::runtime::Handle,
        document_id: String,
        panel: Arc<CodeEditorPanel>,
        now: std::time::Instant,
    ) {
        let client = panel.lsp_client();
        if !client.is_configured() {
            return;
        }
        let Some(uri) = panel.format_uri() else {
            return; // In-memory buffer (no file path): nothing to name to the server.
        };
        let version = panel.buffer_version();
        let previous_sync = self.lsp_doc_sync.get(&document_id).cloned();
        let needs_open = match &previous_sync {
            None => true,
            Some((synced_uri, _)) => synced_uri != &uri,
        };
        if needs_open {
            let language_id = panel.resolved_language().detected.as_str().to_owned();
            let text = panel.buffer().to_string();
            let uri_for_task = uri.clone();
            let lsp_version = i64::try_from(version).unwrap_or(i64::MAX);
            let generation = client.reserve_document_sync_generation();
            let language_for_task = language_id.clone();
            let prior_uri = previous_sync
                .as_ref()
                .and_then(|(prior_uri, _)| (prior_uri != &uri).then(|| prior_uri.clone()));
            rt.spawn(async move {
                if let Some(prior_uri) = prior_uri {
                    client.close_document(&prior_uri).await;
                }
                client
                    .sync_document_generation(
                        generation,
                        &uri_for_task,
                        &language_for_task,
                        lsp_version,
                        &text,
                        false,
                    )
                    .await;
            });
            self.lsp_doc_sync.insert(document_id, (uri, version));
            self.lsp_retry_not_before_by_language
                .insert(language_id, now + std::time::Duration::from_secs(6));
            return;
        }
        if let Some((_, synced_version)) = self.lsp_doc_sync.get(&document_id) {
            if *synced_version != version {
                let text = panel.buffer().to_string();
                let uri_for_task = uri.clone();
                let lsp_version = i64::try_from(version).unwrap_or(i64::MAX);
                let language_id = panel.resolved_language().detected.as_str().to_owned();
                let generation = client.reserve_document_sync_generation();
                rt.spawn(async move {
                    client
                        .sync_document_generation(
                            generation,
                            &uri_for_task,
                            &language_id,
                            lsp_version,
                            &text,
                            false,
                        )
                        .await;
                });
                self.lsp_doc_sync.insert(document_id, (uri, version));
            }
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

    fn code_command_source_is_open(&self, command: &CodeEditorHostCommand) -> bool {
        let matches_document = |tab: &TabState| {
            if !matches!(tab.pane_type, PaneType::CodeSymbol) {
                return false;
            }
            let requested = tab.content_id.as_deref().unwrap_or_default();
            let mounted = if self.editor_mounts.code_documents.contains(requested) {
                requested
            } else {
                ""
            };
            mounted == command.document_id
        };
        if let Some(pane_id) = command.pane_id.as_ref() {
            self.tab_bar_states
                .get(pane_id)
                .is_some_and(|bar| bar.tabs.iter().any(matches_document))
        } else {
            self.tab_bar_states
                .values()
                .any(|bar| bar.tabs.iter().any(matches_document))
        }
    }

    fn pane_type_for(&self, pane_id: &PaneId) -> Option<PaneType> {
        self.tab_bar_states
            .get(pane_id)
            .and_then(|bar| bar.active())
            .map(|tab| tab.pane_type.clone())
            .or_else(|| {
                self.pane_registry
                    .lock()
                    .ok()
                    .and_then(|reg| reg.get(pane_id).map(|record| record.pane_type.clone()))
            })
    }

    fn editor_target_for_pane_type(pane_type: &PaneType) -> Option<ActiveEditorTarget> {
        match pane_type {
            PaneType::CodeSymbol => Some(ActiveEditorTarget::Code),
            PaneType::LoomWikiPage => Some(ActiveEditorTarget::Rich),
            _ => None,
        }
    }

    fn focused_editor_target(&self, ctx: &egui::Context) -> Option<ActiveEditorTarget> {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let focus_owner: Option<PaneId> =
            crate::interop::InteractionBus::with_try_lock(&bus, |b| b.focus_owner().cloned())
                .flatten();
        let focus_owner = focus_owner?;
        self.editor_target_for_pane(&focus_owner)
    }

    /// The pane CUT / COPY / PASTE act on.
    ///
    /// Clipboard commands follow the CARET, so the pane that last had it wins over the shell's `active_pane`
    /// bookkeeping: an operator or out-of-process agent can move the caret into another editor without
    /// `active_pane` following, and a stale selection there must not take the Ctrl+V. It wins only while
    /// that pane shows the default editor, and never when [`Self::command_pane`] has no editor at all.
    fn clipboard_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        let chosen = self.command_pane(ctx)?;
        Some(self.default_editor_with_caret(ctx).unwrap_or(chosen))
    }

    /// The popped-out pane whose window has the focus.
    fn focused_popout_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        if ctx.input(|input| input.viewport().focused.unwrap_or(input.focused)) {
            return None;
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(&bus, |b| b.focus_owner().cloned())
            .flatten()
            .filter(|pane_id| self.popout_manager.is_popped_out(pane_id))
    }

    /// The pane in front of the person: a popped-out editor while its window has the focus, else the
    /// active pane.
    fn front_pane(&self) -> Option<PaneId> {
        self.frame_ctx
            .as_ref()
            .and_then(|ctx| self.focused_popout_pane(ctx))
            .filter(|pane_id| self.editor_target_for_pane(pane_id).is_some())
            .or_else(|| self.active_pane.clone())
    }

    /// The one place that chooses the target of menu, palette and keyboard commands: the pane whose editor
    /// they read and write, which is the pane in front. Without an editor there they reach only the default
    /// editor (the start note, or the code pane without a file), so they go to the pane that last had the
    /// caret only while it shows that one. Otherwise there is no target and they are disabled. The Journal
    /// page has a note of its own, so from there nothing goes into an editor in another pane.
    fn command_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        if let Some((view, _)) = self.focused_handpick_note_binding() {
            return Some(Arc::from(view));
        }
        let front = self.front_pane();
        if front.as_ref().is_some_and(|pane_id| self.shows_journal(pane_id)) {
            return None;
        }
        front
            .filter(|pane_id| self.editor_target_for_pane(pane_id).is_some())
            .or_else(|| self.default_editor_with_caret(ctx))
    }

    /// The pane Save writes: the target of the other commands, and without one the pane that shows the only
    /// note with unsaved text. A note behind another tab or a maximized pane is never chosen.
    fn save_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        use crate::pane_header::NoteSaveState::{Failed, NotSaved};
        if let Some(pane_id) = self.command_pane(ctx) {
            return Some(pane_id);
        }
        if self.front_pane().is_some_and(|pane_id| self.shows_journal(&pane_id)) {
            return None;
        }
        let note = |tab: &TabState| {
            matches!(tab.pane_type, PaneType::LoomWikiPage).then(|| tab.content_id.clone().unwrap_or_default())
        };
        let unsaved: std::collections::BTreeSet<String> = self
            .tab_bar_states
            .values()
            .flat_map(|bar| bar.tabs.iter().filter_map(note))
            .filter(|document| {
                let state = self.editor_mounts.rich_documents.note_save_state(document);
                matches!(state, Some(NotSaved | Failed))
            })
            .collect();
        let only = unsaved.first().filter(|_| unsaved.len() == 1)?;
        self.tab_bar_states
            .iter()
            .filter(|(pane_id, bar)| {
                bar.active().and_then(note).as_ref() == Some(only) && !self.pane_is_hidden(pane_id)
            })
            .map(|(pane_id, _)| pane_id.clone())
            .min()
    }

    fn pane_is_hidden(&self, pane_id: &PaneId) -> bool {
        // A busy layout counts as hidden.
        self.kumihimo_host
            .as_ref()
            .is_some_and(|owner| owner.try_lock().map_or(true, |owner| owner.is_hidden(pane_id)))
    }

    /// The kind of editor in [`Self::command_pane`].
    fn active_editor_target(&self, ctx: &egui::Context) -> Option<ActiveEditorTarget> {
        self.editor_target_for_pane(&self.command_pane(ctx)?)
    }

    /// The pane that last had the caret, while it shows the default editor.
    fn default_editor_with_caret(&self, ctx: &egui::Context) -> Option<PaneId> {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let owner: PaneId =
            crate::interop::InteractionBus::with_try_lock(&bus, |b| b.focus_owner().cloned())
                .flatten()?;
        let shows_default = self
            .tab_bar_states
            .get(&owner)
            .and_then(TabBarState::active)
            .is_none_or(|tab| tab.content_id.as_deref().is_none_or(str::is_empty));
        (shows_default && self.editor_target_for_pane(&owner).is_some()).then_some(owner)
    }

    /// Dispatch the one canonical shared Find command, then mount both native find engines while granting
    /// keyboard focus only to the operator's active pane. No callbacks are registered here: the bus owns a
    /// fixed lifecycle/query/result slot, so repeated commands and remounts cannot accumulate consumers.
    fn dispatch_shared_find_command(
        &mut self,
        ctx: &egui::Context,
        target: ActiveEditorTarget,
    ) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            crate::interop::register_standard_commands(
                bus,
                crate::interop::EditorSurfaceKind::Code,
            );
            bus.dispatch_command(ctx, crate::interop::CMD_FIND)
        })
        .unwrap_or(false);
        if !dispatched {
            return false;
        }

        let code_panel = self.active_mounted_code_panel();
        let pattern = match target {
            ActiveEditorTarget::Code => {
                code_panel.open_find(false);
                let rich_state = self.active_rich_state();
                if let Ok(mut rich) = rich_state.lock() {
                    rich.open_find_replace_passive(false);
                }
                code_panel
                    .find_state()
                    .map(|find| find.query.pattern)
                    .unwrap_or_default()
            }
            ActiveEditorTarget::Rich => {
                code_panel.open_find_passive(false);
                let rich_state = self.active_rich_state();
                rich_state
                    .lock()
                    .ok()
                    .map(|mut rich| {
                        rich.open_find_replace_for_host(false);
                        rich.find_replace
                            .as_ref()
                            .map(|find| find.query.pattern.clone())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default()
            }
        };
        self.apply_shared_find_query(ctx, pattern);
        ctx.request_repaint();
        true
    }

    /// Open the real MT-029 global Find-in-Files surface and join it to the mounted rich-document find
    /// lifecycle through the existing InteractionBus. The query remains owned by the rendered MT-029
    /// panel; this host bridge only observes it and publishes accepted backend rows.
    fn dispatch_shared_find_in_files_command(
        &mut self,
        ctx: &egui::Context,
        replace: bool,
    ) -> bool {
        // It searches the whole workspace: without an editor to join to it, the search surface just opens.
        if self.active_editor_target(ctx).is_none() {
            ctx.request_repaint();
            return self.open_content_on_active_pane(PaneType::FindInFiles, None);
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            crate::interop::register_standard_commands(
                bus,
                crate::interop::EditorSurfaceKind::Code,
            );
            bus.dispatch_command(ctx, crate::interop::CMD_FIND)
        })
        .unwrap_or(false);
        if !dispatched {
            ctx.request_repaint();
            return false;
        }
        let rich_state = self.active_rich_state();
        if let Ok(mut rich) = rich_state.lock() {
            rich.open_find_replace_passive(replace);
        }
        let opened = self.open_content_on_active_pane(PaneType::FindInFiles, None);
        if !opened {
            let _ = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                bus.close_shared_find();
            });
            return false;
        }
        self.shared_find_projection_key = None;
        ctx.request_repaint();
        true
    }

    /// Run one query through both shipped native find state machines and publish the typed result pair on
    /// the same InteractionBus. This is synchronous today, but the bus generation gate already rejects a
    /// stale future asynchronous result after rapid query replacement.
    fn apply_shared_find_query(&mut self, ctx: &egui::Context, pattern: String) {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let Some(query) = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.update_shared_find_query(pattern)
        }) else {
            ctx.request_repaint();
            return;
        };

        let code_panel = self.active_mounted_code_panel();
        if !code_panel.is_find_open() {
            code_panel.open_find_passive(false);
        }
        if code_panel
            .find_state()
            .is_some_and(|find| find.query.pattern != query.pattern)
        {
            code_panel.set_find_query(query.pattern.clone());
        }
        let code_hits = code_panel
            .find_state()
            .map(|find| find.matches.len())
            .unwrap_or_default();

        let rich_state = self.active_rich_state();
        let Some(note_hits) = rich_state.lock().ok().and_then(|mut rich| {
            let document = rich.with_document(Clone::clone).ok()?;
            if rich.find_replace.is_none() {
                rich.open_find_replace_passive(false);
            }
            if let Some(mut find) = rich.find_replace.take() {
                if find.query.pattern != query.pattern {
                    find.query.pattern = query.pattern.clone();
                }
                // Rescan even when the text is unchanged so document edits are reflected in the typed
                // result pair without waiting for another query edit.
                find.rescan(&document);
                let hits = find.scan.len();
                rich.find_replace = Some(find);
                Some(hits)
            } else {
                Some(0)
            }
        }) else {
            // A concurrent rich-editor operation owns the state this frame. Keep the current typed result
            // provisional and retry; never publish a fabricated zero-note result for lock contention.
            ctx.request_repaint();
            return;
        };

        let published = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.publish_shared_find_results(
                &query,
                crate::interop::SharedCodeFindResults {
                    entries: Vec::new(),
                    mounted_match_count: code_hits,
                },
                crate::interop::SharedNoteFindResults {
                    entries: Vec::new(),
                    mounted_match_count: note_hits,
                },
            )
        })
        .unwrap_or(false);
        if !published {
            ctx.request_repaint();
        }
    }

    /// Observe the rendered MT-029 state after the pane frame, project only current backend rows into
    /// typed code/note lanes, and run the same query through the mounted rich-document find engine.
    fn drive_shared_find_in_files(&mut self, ctx: &egui::Context) {
        let workspace_generation = self
            .find_in_files_shared
            .lock()
            .map(|shared| shared.workspace_generation)
            .unwrap_or_default();
        let state_handle = Arc::clone(&self.find_in_files_state);
        let active_pane = self.active_pane.clone();
        let Some((pattern, projection_key, projection)) =
            state_handle.lock().ok().and_then(|states| {
                let state = active_pane
                    .as_ref()
                    .and_then(|pane_id| states.get(pane_id))
                    .or_else(|| states.values().next())?;
                let pattern = state.query.clone();
                let current_search_key = state.current_search_key();
                let results_are_current = !pattern.trim().is_empty()
                    && !state.search_in_flight()
                    && state.result_set_key.as_deref() == Some(current_search_key.as_str());
                let projection_key = (
                    workspace_generation,
                    state.results_generation(),
                    pattern.clone(),
                    results_are_current,
                );
                let projection = (self.shared_find_projection_key.as_ref()
                    != Some(&projection_key))
                .then(|| {
                    if results_are_current {
                        crate::find_in_files::shared_editor_find_entries(&state.results)
                    } else {
                        (Vec::new(), Vec::new())
                    }
                });
                Some((pattern, projection_key, projection))
            })
        else {
            ctx.request_repaint();
            return;
        };
        let projection_changed = projection.is_some();
        if let Some((code, note)) = projection {
            self.shared_find_projection_key = Some(projection_key);
            self.shared_find_code_entries = code;
            self.shared_find_note_entries = note;
        }

        let rich_state = self.active_rich_state();
        let Some(note_hits) = rich_state.lock().ok().and_then(|mut rich| {
            let document = rich.with_document(Clone::clone).ok()?;
            if rich.find_replace.is_none() {
                rich.open_find_replace_passive(false);
            }
            if let Some(mut find) = rich.find_replace.take() {
                if find.query.pattern != pattern {
                    find.query.pattern = pattern.clone();
                }
                find.rescan(&document);
                let hits = find.scan.len();
                rich.find_replace = Some(find);
                Some(hits)
            } else {
                Some(0)
            }
        }) else {
            ctx.request_repaint();
            return;
        };

        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let published = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            let query = bus.update_shared_find_query(pattern);
            if !projection_changed
                && bus.shared_find_results().query == query
                && bus.shared_find_results().note.mounted_match_count == note_hits
            {
                return true;
            }
            bus.publish_shared_find_results(
                &query,
                crate::interop::SharedCodeFindResults {
                    entries: self.shared_find_code_entries.clone(),
                    mounted_match_count: 0,
                },
                crate::interop::SharedNoteFindResults {
                    entries: self.shared_find_note_entries.clone(),
                    mounted_match_count: note_hits,
                },
            )
        })
        .unwrap_or(false);
        if !published {
            ctx.request_repaint();
        }
    }

    /// Post-render shared Find driver. Reading after pane rendering captures a query typed this frame. If
    /// the active pane closed its native find UI, the shared lifecycle closes instead of reopening it on
    /// the next frame (Escape remains lifecycle-safe).
    fn drive_shared_find(&mut self, ctx: &egui::Context) {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let Some(active) =
            crate::interop::InteractionBus::with_try_lock(&bus, |bus| bus.shared_find_is_active())
        else {
            ctx.request_repaint();
            return;
        };
        let global_find_active = self
            .active_pane
            .as_ref()
            .and_then(|pane_id| self.pane_type_for(pane_id))
            == Some(PaneType::FindInFiles);
        if active && global_find_active {
            self.drive_shared_find_in_files(ctx);
            return;
        }
        let Some(target) = self.active_editor_target(ctx) else {
            return;
        };
        let active_pattern = match target {
            ActiveEditorTarget::Code => self
                .active_mounted_code_panel()
                .find_state()
                .map(|find| find.query.pattern),
            ActiveEditorTarget::Rich => {
                let rich_state = self.active_rich_state();
                rich_state.lock().ok().and_then(|rich| {
                    rich.find_replace
                        .as_ref()
                        .map(|find| find.query.pattern.clone())
                })
            }
        };
        if !active {
            // A pane-local Ctrl+F is also an operator-facing Find entry. Detect the native panel opened by
            // that real shortcut, dispatch the same canonical bus command exactly once, and mount only the
            // inactive half passively. Menu/palette Find already activated the bus before reaching here.
            let Some(pattern) = active_pattern else {
                return;
            };
            let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                crate::interop::register_standard_commands(
                    bus,
                    crate::interop::EditorSurfaceKind::Code,
                );
                bus.dispatch_command(ctx, crate::interop::CMD_FIND)
            })
            .unwrap_or(false);
            if !dispatched {
                ctx.request_repaint();
                return;
            }
            match target {
                ActiveEditorTarget::Code => {
                    let rich_state = self.active_rich_state();
                    if let Ok(mut rich) = rich_state.lock() {
                        rich.open_find_replace_passive(false);
                    };
                }
                ActiveEditorTarget::Rich => {
                    self.active_mounted_code_panel().open_find_passive(false);
                }
            }
            self.apply_shared_find_query(ctx, pattern);
            return;
        }

        if let Some(pattern) = active_pattern {
            self.apply_shared_find_query(ctx, pattern);
        } else {
            // Shared Find closes as one lifecycle: Escape in the active pane must not leave the passive
            // half open, nor may that passive half auto-reactivate the command after focus changes.
            self.active_mounted_code_panel().close_find();
            let rich_state = self.active_rich_state();
            if let Ok(mut rich) = rich_state.lock() {
                rich.find_replace = None;
            }
            let _ = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                bus.close_shared_find();
            });
        }
    }

    fn dispatch_clipboard_editor_command(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        command_id: &str,
    ) -> bool {
        use crate::command_registry as cr;
        match (self.editor_target_for_pane(pane_id), command_id) {
            (Some(ActiveEditorTarget::Code), cr::CMD_EDITOR_EDIT_COPY) => {
                self.copy_code_selection_to_bus(ctx, pane_id, false)
            }
            (Some(ActiveEditorTarget::Code), cr::CMD_EDITOR_EDIT_CUT) => {
                self.copy_code_selection_to_bus(ctx, pane_id, true)
            }
            (Some(ActiveEditorTarget::Rich), cr::CMD_EDITOR_EDIT_COPY) => {
                self.copy_rich_selection_to_bus(ctx, pane_id, false)
            }
            (Some(ActiveEditorTarget::Rich), cr::CMD_EDITOR_EDIT_CUT) => {
                self.copy_rich_selection_to_bus(ctx, pane_id, true)
            }
            (Some(_), cr::CMD_EDITOR_EDIT_PASTE) => self.request_system_paste(ctx, pane_id),
            _ => false,
        }
    }

    /// EDIT > Paste and the palette Paste. An app may only read the system clipboard through the window,
    /// which answers with a `Paste` event in the next frame, so the pane that asked is remembered and
    /// [`Self::apply_requested_system_paste`] completes the paste.
    fn request_system_paste(&mut self, ctx: &egui::Context, pane_id: &PaneId) -> bool {
        let asked: PastePending = (Some(pane_id.clone()), ctx.cumulative_frame_nr());
        ctx.data_mut(|data| data.insert_temp(paste_pending_id(), asked));
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        ctx.request_repaint();
        true
    }

    /// Complete a paste asked for in an earlier frame, unless the operator has gone to another editor
    /// pane in between. Without a real window nobody answers the request (headless runs); the clip
    /// copied inside Handshake is then the clipboard.
    fn apply_requested_system_paste(&mut self, ctx: &egui::Context) {
        let pending = ctx.data(|data| data.get_temp::<PastePending>(paste_pending_id()));
        let Some((asked_by, _)) = pending.filter(|(_, frame)| *frame < ctx.cumulative_frame_nr())
        else {
            return;
        };
        ctx.data_mut(|data| data.remove::<PastePending>(paste_pending_id()));
        let text = ctx.input_mut(|input| {
            let index = input.events.iter().position(|event| matches!(event, egui::Event::Paste(_)))?;
            match input.events.remove(index) {
                egui::Event::Paste(text) => Some(text),
                _ => None,
            }
        });
        let has_window = ctx.input(|input| input.viewport().native_pixels_per_point.is_some());
        if text.is_none() && has_window {
            return; // the system clipboard is empty or holds no text
        }
        if self.clipboard_pane(ctx) == asked_by {
            self.paste_into_clipboard_target(ctx, text.as_deref());
        }
    }

    /// Paste into the editor that holds the caret; `system_text` is what the system clipboard holds, when
    /// that is known.
    fn paste_into_clipboard_target(&mut self, ctx: &egui::Context, system_text: Option<&str>) {
        let Some(pane_id) = self.clipboard_pane(ctx) else {
            return;
        };
        let pasted = match self.editor_target_for_pane(&pane_id) {
            Some(ActiveEditorTarget::Code) => self.paste_bus_into_code(ctx, &pane_id, system_text),
            Some(ActiveEditorTarget::Rich) => self.paste_bus_into_rich(ctx, &pane_id, system_text),
            None => false,
        };
        if pasted {
            ctx.request_repaint();
        }
    }

    fn copy_code_selection_to_bus(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        cut: bool,
    ) -> bool {
        let panel = self.code_panel_in(Some(pane_id)).1;
        let sink = crate::rich_editor::properties::metadata_client::EguiClipboard::new(ctx.clone());
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let copied = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            crate::code_editor::interop_adapter::register(b);
            crate::code_editor::interop_adapter::copy_to_bus(b, &panel, pane_id.clone(), &sink)
        })
        .unwrap_or(false);
        if !copied || !cut {
            return copied;
        }

        let before = panel.buffer();
        let deleted = panel.delete_text();
        if deleted > 0 {
            let after = panel.buffer();
            let pane_id_for_undo = pane_id.clone();
            crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                crate::code_editor::interop_adapter::push_code_edit_undo(
                    b,
                    pane_id_for_undo,
                    &panel,
                    before,
                    after,
                    "code: cut",
                );
            });
        }
        copied
    }

    fn paste_bus_into_code(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        system_text: Option<&str>,
    ) -> bool {
        let panel = self.code_panel_in(Some(pane_id)).1;
        let before = panel.buffer();
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(
            &bus, crate::code_editor::interop_adapter::register);
        let applied = crate::interop::InteractionBus::text_to_paste(&bus, system_text)
            .map_or(0, |text| panel.insert_text(&text));
        if applied == 0 {
            return false;
        }
        let after = panel.buffer();
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            crate::code_editor::interop_adapter::push_code_edit_undo(
                b,
                pane_id.clone(),
                &panel,
                before,
                after,
                "code: paste",
            );
        });
        true
    }

    fn note_takes_edits(&self, view: Option<RichDocumentViewKey>) -> bool {
        let loaded = view
            .as_ref()
            .filter(|(_, id)| !crate::editor_pane_factories::is_new_note_id(id))
            .is_none_or(|(pane_id, document_id)| {
                self.editor_mounts.rich_documents.is_view_ready(document_id, pane_id)
            });
        let rich_state = self.rich_state_of(view);
        let shown_read_only = rich_state.lock().map_or(true, |state| state.shown_read_only);
        loaded && !shown_read_only
    }

    fn copy_rich_selection_to_bus(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        cut: bool,
    ) -> bool {
        let view = self.note_view_in(pane_id);
        if cut && !self.note_takes_edits(view.clone()) {
            return false;
        }
        let text = {
            let rich_state = self.rich_state_of(view.clone());
            let Ok(state) = rich_state.lock() else {
                return false;
            };
            state.selected_text().map(|(_, _, _, text)| text)
        };
        let Some(text) = text else {
            return false;
        };
        let sink = crate::rich_editor::properties::metadata_client::EguiClipboard::new(ctx.clone());
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let copied = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            crate::rich_editor::interop_adapter::register(b);
            crate::rich_editor::interop_adapter::copy_text_to_bus(b, &text, &sink)
        })
        .unwrap_or(false);
        if copied && cut {
            let rich_state = self.rich_state_of(view);
            if let Ok(mut state) = rich_state.lock() {
                let _ = state.delete_selection_for_host();
            };
        }
        copied
    }

    fn paste_bus_into_rich(
        &mut self,
        ctx: &egui::Context,
        pane_id: &PaneId,
        system_text: Option<&str>,
    ) -> bool {
        let view = self.note_view_in(pane_id);
        if !self.note_takes_edits(view.clone()) {
            return false;
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(
            &bus, crate::rich_editor::interop_adapter::register);
        let Some(text) = crate::interop::InteractionBus::text_to_paste(&bus, system_text) else {
            return false;
        };
        let rich_state = self.rich_state_of(view);
        let Ok(mut state) = rich_state.lock() else {
            return false;
        };
        crate::rich_editor::interop_adapter::paste_into_rich_state(&mut state, &text)
    }

    fn editor_target_for_pane(&self, pane_id: &PaneId) -> Option<ActiveEditorTarget> {
        if self.focused_handpick_note_binding()
            .is_some_and(|(view, _)| view == pane_id.as_ref()) {
            return Some(ActiveEditorTarget::Rich);
        }
        if self.pane_is_empty(pane_id) {
            return None;
        }
        self.pane_type_for(pane_id)
            .as_ref()
            .and_then(Self::editor_target_for_pane_type)
    }

    /// A pane whose last tab was closed has no editor, whatever its record still says.
    fn pane_is_empty(&self, pane_id: &PaneId) -> bool {
        self.tab_bar_states.get(pane_id).is_some_and(|bar| bar.tabs.is_empty())
    }

    /// WP-KERNEL-012 MT-071: whether the FOCUSED pane this frame is the mounted code editor
    /// (`PaneType::CodeSymbol`). Reads the MT-035 [`InteractionBus`](crate::interop::InteractionBus)
    /// focus owner (the SAME focus seam the unified-undo enable predicates use) and resolves it against
    /// the pane registry. The editor status-bar segments render ONLY when this is true, so they HIDE the
    /// moment a non-code pane takes focus (AC-005) and never carry stale editor metadata. A contended bus
    /// lock or poisoned registry fails closed (no segments this frame, re-evaluated next frame).
    fn focused_pane_is_code_editor(&self, ctx: &egui::Context) -> bool {
        self.focused_editor_target(ctx) == Some(ActiveEditorTarget::Code)
    }

    /// WP-KERNEL-012 MT-071: the live editor file-metadata snapshot for the status-bar segments, or
    /// `None` when the focused pane is NOT a code editor (so the cluster hides — AC-005). Built each frame
    /// from the SAME mounted [`CodeEditorPanel`](crate::code_editor::panel::CodeEditorPanel) the host
    /// drives (the single doc-model source of truth — RISK-004), so the segments reflect the active
    /// document's real language / EOL / indent / encoding / whitespace state and never a parallel store.
    fn editor_segment_state(&self, ctx: &egui::Context) -> Option<EditorMetaSegmentState> {
        let panel = self.focused_pane_is_code_editor(ctx)
            .then(|| self.active_mounted_code_panel());
        CodeEditorPanel::sync_language_picker_target(ctx, panel.as_ref());
        panel.map(|panel| EditorMetaSegmentState::from_panel(&panel))
    }

    /// WP-KERNEL-012 MT-071: apply a typed [`EditorSegmentAction`] the status-bar segment emitted back
    /// onto the FOCUSED code document's MT-010 model (the "segment reports, the shell applies" discipline
    /// — RISK-004). Each arm routes to the existing panel mutator: language override, single-undo EOL
    /// convert, indent style (flips the Tab key), in-process encoding reopen (surfacing the typed `Err`),
    /// render-whitespace flip, or clipboard copy. Returns `true` when the action mutated state worth a
    /// repaint. NO backend call (the encoding reopen is the in-process MT-010 re-decode — RISK-005).
    fn apply_editor_segment_action(
        &self,
        ctx: &egui::Context,
        action: EditorSegmentAction,
    ) -> bool {
        let panel = self.active_mounted_code_panel();
        match action {
            EditorSegmentAction::SetLanguage(lang) => {
                self.focused_pane_is_code_editor(ctx)
                    && panel.apply_language_picker_selection(ctx, lang)
            }
            EditorSegmentAction::ConvertEol(eol) => panel.convert_eol(eol),
            EditorSegmentAction::SetIndent(style) => {
                panel.set_indent_style(style);
                true
            }
            EditorSegmentAction::ReopenWithEncoding(encoding) => {
                match panel.reopen_with_encoding(encoding) {
                    Ok(()) => true,
                    Err(message) => {
                        // Surface the typed reopen failure (e.g. in-memory buffer with no file path) as an
                        // honest non-fatal note rather than a silent no-op — the encoding does not change.
                        eprintln!("MT-071 reopen-with-encoding: {message}");
                        false
                    }
                }
            }
            EditorSegmentAction::SetRenderWhitespace(on) => {
                panel.set_render_whitespace(on);
                true
            }
            EditorSegmentAction::CopySegmentText(text) => {
                ctx.copy_text(text);
                true
            }
        }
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

    fn refresh_mcp_durability_binding(&mut self, base_url: &str) {
        self.mcp_durability_generation = self.mcp_durability_generation.wrapping_add(1);
        if !self.workspace_is_open() {
            self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).clear_workspace_activation_readback();
            *self.mcp_durability.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return;
        }
        let binding = self.diagnostic_provenance.as_ref().zip(self.local_account.context())
            .filter(|(_, account)| account.is_active())
            .map(|(provenance, account)| crate::mcp::server::ArgusDurabilityBinding {
                generation: self.mcp_durability_generation,
                diagnostics_session_id: provenance.session_id(),
                client: crate::backend_client::ArgusActionReceiptClient::new(base_url)
                    .with_authenticated_context(Some(account.clone()))
                    .with_workspace_id(&self.active_project_id),
                signing_secret: provenance.argus_signing_secret_provider(),
            });
        *self.mcp_durability.lock().unwrap_or_else(|e| e.into_inner()) = binding;
    }

    fn bind_backend_clients(&mut self, base_url: &str, handle: tokio::runtime::Handle) {
        self.factories.insert(
            PaneType::ModelRuntime,
            Box::new(crate::model_runtime_panel::ModelRuntimePaneFactory::with_transport(
                Arc::new(
                    crate::backend_client::ModelRuntimeRegistryClient::new(base_url, handle.clone())
                        .with_authenticated_context(self.local_account.context().cloned()),
                ),
            )),
        );
        self.factories.insert(
            PaneType::Wp1OrchestrationConsole,
            Box::new(crate::console_stream_pane::ConsoleStreamPaneFactory::with_transport(
                Arc::new(
                    crate::backend_client::ConsoleStreamClient::new(base_url, handle.clone())
                        .with_authenticated_context(self.local_account.context().cloned()),
                ),
            )),
        );
        self.waiting_items = crate::waiting_items::WaitingItems::new(
            base_url, handle.clone(), self.local_account.context().cloned(),
        );
        let operator_chat_client = Arc::new(
            crate::backend_client::OperatorChatClient::new(base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
        );
        if let Ok(mut chat) = self.runtime_chat_panel.lock() {
            let client = crate::runtime_chat::RuntimeChatClient::new(base_url, handle.clone());
            if self.local_account.context().is_some() {
                chat.rebind_client(client.with_operator_chat(operator_chat_client.clone()));
            } else if chat.is_connected() {
                chat.rebind_client(client);
            }
        }
        let operator_chat = crate::operator_chat_pane::OperatorChatLaunchPaneFactory::with_client(
            operator_chat_client,
        ).with_waiting_list(Arc::new(self.waiting_items.clone()));
        self.operator_chat_inventory_refresh = self.local_account.context()
            .and_then(|account| operator_chat.inventory_refresh_handle(account.clone()));
        self.factories.insert(PaneType::OperatorChatLaunch, Box::new(operator_chat));
        self.factories.insert(PaneType::Jobs, Box::new(self.waiting_items.clone()));
        self.workspaces.opening.close();
        self.refresh_mcp_durability_binding(base_url);
        self.swarm_concurrency_epoch = self.swarm_concurrency_epoch.wrapping_add(1);
        self.swarm_concurrency_pending = None;
        self.swarm_model_sessions = crate::settings_dialog::SwarmModelSessionsSettingsState::default();
        self.swarm_concurrency_poll_after = None;
        self.swarm_concurrency_refresh_pending = self.settings_open;
        self.factories.insert(PaneType::SwarmLaneDiagnostics, Box::new(
            crate::swarm_lane_diagnostics::SwarmLaneDiagnosticsPaneFactory::with_transport(Arc::new(
                crate::backend_client::SwarmLaneDiagnosticsClient::new(base_url, handle.clone())
                    .with_authenticated_context(self.local_account.context().cloned()),
            )),
        ));
        self.retain_unconfirmed_cloud_login();
        self.cloud_cli_start_in_flight = false;
        self.clear_cloud_edit_state();
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
            &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
        self.cloud_epoch = self.cloud_epoch.wrapping_add(1);
        self.invalidate_cloud_host();
        self.cloud_panel_generation = self.cloud_panel_generation.wrapping_add(1);
        self.cloud_login_cancel_pending = None;
        self.cloud_models = crate::settings_dialog::CloudModelsSettingsState::default();
        self.cloud_access_cell = Arc::new(Mutex::new(Vec::new()));
        self.cloud_refresh_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.cli_login_poll_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.cloud_access_client = Some(
            crate::backend_client::CloudAccessClient::new(base_url)
                .with_authenticated_context(self.local_account.context().cloned()),
        );
        self.cloud_access_refresh_pending = self.settings_open;
        self.quick_switcher.forget();
        // MT-024: the drawer card-action client too, so the confirm-discard -> DELETE wire test (mirroring
        // PROOF-024-2(e)) can drive the REAL dispatch path against a localhost capture server.
        self.drawer_action_client = Some(crate::backend_client::DrawerActionClient::new(
            base_url,
            handle.clone(),
        ));
        // MT-156: /atelier/* requires the account session.
        self.rebind_atelier_client(Some(
            crate::backend_client::AtelierClient::new(base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
        ));
        // MT-028 remediation: the mounted Loom Search factory owns its transport client just like
        // Find-in-Files. Rebind the concrete factory too, otherwise a managed-runtime proof (and any
        // future explicit backend adapter) changes the app clients while Loom Search silently keeps
        // calling the production default URL.
        self.factories.insert(
            PaneType::LoomSearchV2,
            Box::new(crate::loom_search_v2::LoomSearchV2PaneFactory::new(
                crate::backend_client::LoomSearchV2Client::new(base_url, handle.clone())
                    .with_authenticated_context(self.local_account.context().cloned()),
                Arc::clone(&self.loom_search_v2_shared),
            )),
        );
        // MT-029: the mounted Find-in-Files factory owns its clients, so rebinding the app test backend
        // must replace that concrete factory too. Otherwise a production-mounted integration proof still
        // talks to the hard-coded production URL while every other app client uses the managed backend.
        let find_in_files_factory = crate::find_in_files::FindInFilesPaneFactory::new(
            crate::backend_client::WorkspaceSearchClient::new(base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
            crate::backend_client::RichDocClient::new(base_url, handle.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
            Arc::clone(&self.find_in_files_shared),
        );
        self.find_in_files_state = find_in_files_factory.states_handle();
        self.shared_find_projection_key = None;
        self.shared_find_code_entries.clear();
        self.shared_find_note_entries.clear();
        self.factories
            .insert(PaneType::FindInFiles, Box::new(find_in_files_factory));
        // MT-034/MT-065: Quick Switcher search and the follow-up code-symbol resolver are one
        // production navigation path. Keep both clients on the same explicitly bound backend;
        // otherwise a managed-runtime search can return an entity from `base_url` and Enter can
        // silently point-get that same id from the production default instead.
        let client = CodeNavClient::new(base_url)
            .with_authenticated_context(self.local_account.context().cloned());
        self.editor_mounts.code_documents.install_code_nav_client(client.clone());
        self.code_opening.client = client;
        self.rich_doc_base_url = base_url.to_owned();
        if let Ok(mut session) = self.editor_mounts.session.lock() {
            session.backend_base_url = base_url.to_owned();
        }
        for rich_state in self.editor_mounts.rich_documents.states() {
            rich_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .rebind_backend(base_url);
        }
        if let Ok(mut slot) = self.rich_doc_load_cell.lock() {
            slot.clear();
        }
        let _ = self.note_loads.update(self.frame_counter, NoteEvent::Rebind);
        self.pending_note_references.clear();
        self.left_rail
            .project_tree
            .bind_authenticated_context(self.local_account.context().cloned());
        self.left_rail
            .project_tree
            .load_from_backend(base_url, &handle);
        self.runtime_handle = Some(handle);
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

    /// Open a `(PaneType, content_id)` tab on the module-target pane, labelled `label`, and make it the
    /// active tab + pane. The shared tab-open primitive behind the [`ShellNavigator`] arms: it
    /// de-duplicates by `(pane_type, content_id)` via `insert_tab`, activates the resulting tab, and
    /// focuses the pane. Returns the surface name on success, or `None` when there is no pane to open on
    /// (a headless empty surface) so the navigator can map that to [`NavDispatchOutcome::NoTargetPane`].
    fn open_navigator_tab(
        &mut self,
        pane_type: PaneType,
        content_id: String,
        label: &str,
    ) -> Option<String> {
        let sidebar_block_to_bind =
            if matches!(pane_type, PaneType::LoomBlock) && !content_id.is_empty() {
                Some(content_id.clone())
            } else {
                None
            };
        let pane_type = page_of(pane_type, Some(&content_id));
        let surface = pane_type.label();
        let existing_tab_pane = self.navigator_existing_tab_pane(&pane_type, &content_id);
        let pane_id = existing_tab_pane
            .clone()
            .or_else(|| self.navigator_target_pane(&pane_type))?;
        // Reopening a Notes document MUST re-dispatch its authoritative load, even when a tab for it
        // already exists.
        //
        // `existing_tab_pane.is_none() &&` was added at 459cd055 ("wait for active notes save
        // readiness") and silently broke every REOPEN path: `navigator_existing_tab_pane` matches on
        // pane_type + content_id, so a second open of the same document always resolves to a tab and
        // skipped the invalidate. Without it `mark_view_loading` never runs, `is_view_ready` stays
        // true, and the per-frame dispatcher refuses to load (app.rs:15980-15995) — so no second
        // GET /knowledge/documents/:id, no rebuilt DraftManager, and no `check_on_mount()`. Draft
        // recovery on a second open could not fire at all.
        //
        // This restores the pre-459cd055 behaviour and matches the exact-pane sibling
        // `open_navigator_tab_in_pane`, which invalidates unconditionally for LoomWikiPage — the two
        // entry points had drifted apart.
        //
        let doc_to_reload = if matches!(pane_type, PaneType::LoomWikiPage) && !content_id.is_empty()
        {
            Some(content_id.clone())
        } else {
            None
        };
        if let Some(bar) = self.tab_bar_states.get_mut(&pane_id) {
            let tab = TabState {
                pane_type,
                content_id: Some(content_id),
                pinned: false,
                dirty: false,
                label_override: Some(label.to_owned()),
            };
            let idx = bar.insert_tab(tab);
            bar.activate(idx);
        }
        self.active_pane = Some(pane_id.clone());
        if let Some(document_id) = doc_to_reload.as_deref() {
            self.invalidate_rich_document_view_load(pane_id.as_ref(), document_id);
        }
        if let Some(block_id) = sidebar_block_to_bind.as_deref() {
            self.editor_mounts.secondary.sidebar.show_block(block_id);
        }
        Some(surface)
    }

    /// Exact-pane counterpart used only by pane-addressed NavigationTarget requests. Unlike the
    /// general quick-switcher path, this never falls back to another live pane when `pane_id` is stale.
    fn open_navigator_tab_in_pane(
        &mut self,
        pane_id: &str,
        pane_type: PaneType,
        content_id: String,
        label: &str,
    ) -> Option<String> {
        let pane_id = self
            .tab_bar_states
            .keys()
            .find(|candidate| candidate.as_ref() == pane_id)
            .cloned()?;
        let pane_type = page_of(pane_type, Some(&content_id));
        let surface = pane_type.label();
        let doc_to_reload = (matches!(pane_type, PaneType::LoomWikiPage) && !content_id.is_empty())
            .then(|| content_id.clone());
        let bar = self.tab_bar_states.get_mut(&pane_id)?;
        let index = bar.insert_tab(TabState {
            pane_type,
            content_id: Some(content_id),
            pinned: false,
            dirty: false,
            label_override: Some(label.to_owned()),
        });
        bar.activate(index);
        self.active_pane = Some(pane_id.clone());
        if let Some(document_id) = doc_to_reload.as_deref() {
            self.invalidate_rich_document_view_load(pane_id.as_ref(), document_id);
        }
        Some(surface)
    }

    /// Focus the mounted code surface without minting a symbol-identity tab. A code-reference click is
    /// resolved asynchronously to a canonical file document; retaining an intermediate tab keyed by the
    /// symbol id would leave an inert tab behind after that file opens. Reuse the currently active code
    /// tab in the deterministic code pane, or seed one content-less code tab when the surface is absent.
    fn focus_code_navigation_surface(&mut self) -> Option<String> {
        let pane_type = PaneType::CodeSymbol;
        let active_code_pane = self.active_pane.as_ref().and_then(|pane_id| {
            self.tab_bar_states
                .get(pane_id)
                .and_then(TabBarState::active)
                .is_some_and(|tab| tab.pane_type == pane_type)
                .then(|| pane_id.clone())
        });
        let pane_id = active_code_pane
            .or_else(|| self.navigator_existing_surface_pane(&pane_type))
            .or_else(|| self.navigator_target_pane(&pane_type))?;
        let bar = self.tab_bar_states.get_mut(&pane_id)?;
        let index = if bar.active().is_some_and(|tab| tab.pane_type == pane_type) {
            bar.active_index
        } else if let Some(index) = bar.tabs.iter().position(|tab| tab.pane_type == pane_type) {
            index
        } else {
            bar.insert_tab(TabState::new(pane_type.clone()))
        };
        bar.activate(index);
        self.active_pane = Some(pane_id);
        self.active_mounted_code_panel().request_text_focus();
        Some(pane_type.label())
    }

    fn focus_code_navigation_surface_in_pane(&mut self, pane_id: &str) -> Option<String> {
        let pane_id = self
            .tab_bar_states
            .keys()
            .find(|candidate| candidate.as_ref() == pane_id)
            .cloned()?;
        let pane_type = PaneType::CodeSymbol;
        let bar = self.tab_bar_states.get_mut(&pane_id)?;
        let index = if bar.active().is_some_and(|tab| tab.pane_type == pane_type) {
            bar.active_index
        } else if let Some(index) = bar.tabs.iter().position(|tab| tab.pane_type == pane_type) {
            index
        } else {
            bar.insert_tab(TabState::new(pane_type.clone()))
        };
        bar.activate(index);
        self.active_pane = Some(pane_id);
        self.active_mounted_code_panel().request_text_focus();
        Some(pane_type.label())
    }

    /// Open a code target in the pane that issued the navigation. Detached panes keep their own tab
    /// stack and never redirect a background hit into whichever docked pane happens to be active.
    fn open_code_document_tab_on_origin(
        &mut self,
        origin_pane: Option<PaneId>,
        content_id: String,
        label: &str,
    ) -> bool {
        let Some(pane_id) =
            origin_pane.or_else(|| self.navigator_target_pane(&PaneType::CodeSymbol))
        else {
            return false;
        };
        let Some(bar) = self.tab_bar_states.get_mut(&pane_id) else {
            return false;
        };
        let index = bar.insert_tab(TabState {
            pane_type: PaneType::CodeSymbol,
            content_id: Some(content_id),
            pinned: false,
            dirty: false,
            label_override: Some(label.to_owned()),
        });
        bar.activate(index);
        if !self.popout_manager.is_popped_out(&pane_id) {
            self.active_pane = Some(pane_id);
        }
        true
    }

    /// Target pane for navigation-bus opens. If the operator has focused a pane, route there. If no
    /// active pane exists yet (fresh launch / model-open path), prefer a pane that already hosts the
    /// requested surface so "open document" uses the seeded Notes pane and "open symbol" uses the seeded
    /// code pane instead of duplicating a second editor in pane-a. Falls back to the existing deterministic
    /// module target when no matching surface is open.
    fn navigator_target_pane(&self, pane_type: &PaneType) -> Option<PaneId> {
        if let Some(active) = &self.active_pane {
            if self
                .tab_bar_states
                .get(active)
                .and_then(|bar| bar.active())
                .is_some_and(|tab| tab.pane_type == *pane_type)
            {
                return Some(active.clone());
            }
        }
        if matches!(pane_type, PaneType::LoomWikiPage) {
            if let Some(pane_id) = self.navigator_existing_surface_pane(pane_type) {
                return Some(pane_id);
            }
        }
        if let Some(active) = &self.active_pane {
            if self.tab_bar_states.contains_key(active) {
                return Some(active.clone());
            }
        }
        self.navigator_existing_surface_pane(pane_type)
            .or_else(|| self.module_target_pane())
    }

    fn navigator_existing_tab_pane(
        &self,
        pane_type: &PaneType,
        content_id: &str,
    ) -> Option<PaneId> {
        let mut candidates: Vec<PaneId> = self
            .tab_bar_states
            .iter()
            .filter(|(_, bar)| {
                bar.tabs.iter().any(|tab| {
                    tab.pane_type == *pane_type && tab.content_id.as_deref() == Some(content_id)
                })
            })
            .map(|(pane_id, _)| pane_id.clone())
            .collect();
        candidates.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        candidates.into_iter().next()
    }

    fn navigator_existing_surface_pane(&self, pane_type: &PaneType) -> Option<PaneId> {
        let mut candidates: Vec<PaneId> = self
            .tab_bar_states
            .iter()
            .filter(|(_, bar)| bar.tabs.iter().any(|tab| tab.pane_type == *pane_type))
            .map(|(pane_id, _)| pane_id.clone())
            .collect();
        candidates.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        candidates.into_iter().next()
    }

    /// Mount the persistent Handpick header and retain the legacy search intent.
    fn drive_search_rail(&mut self, ctx: &egui::Context) {
        let has_workspace = !self.active_project_id.is_empty();
        let palette = self.current_theme.palette();
        let colors = crate::search_rail::RailVisuals {
            active_pill_bg: palette.accent_soft,
            inactive_pill_bg: palette.raised_bg(),
            text: palette.text,
            accent: palette.accent,
        };
        let current_note = self
            .active_rich_document_id()
            .map(|_| self.active_rich_state());
        let command_context = self.editor_menu_enable_context(ctx);
        self.handpick_header.set_command_context(command_context);
        let (frame, picked) = crate::search_rail::show_header(
            ctx,
            crate::search_rail::RailView {
                has_workspace,
                colors,
            },
            &mut self.handpick_header,
            &self.active_project_id,
            self.local_account.context().cloned(),
            self.runtime_handle.as_ref(),
            &self.rich_doc_base_url,
            !self.capturing_snapshot,
            current_note,
            &self.editor_mounts.rich_documents,
            &self.editor_mounts.rich_embedded_mount,
        );
        if let Some(command_id) = self.handpick_header.take_command_action() {
            let allowed = self.local_account.context().is_some_and(|account| account.is_active())
                && crate::command_registry::all_commands().iter().find(|command| command.id == command_id)
                    .is_some_and(|command| !crate::command_registry::effective_disabled(command,
                        self.editor_menu_enable_context(ctx)));
            if allowed {
                self.dispatch_palette_action(ctx, command_id);
            }
        }
        for (view_id, document_id) in self.handpick_header.take_released_note_bindings() {
            let store = &self.editor_mounts.rich_documents;
            if store.view_keys_for_content_id(&document_id).iter().any(|(view, _)| view == &view_id) {
                let remaining = self.retained_rich_document_views(&document_id);
                if let Some(closed) = store.retire_closed_view(&document_id, &view_id, &remaining) {
                    self.forget_undo_document(&closed);
                }
            }
            let _ = self.note_loads.update(self.frame_counter, NoteEvent::Retire(&(view_id, document_id)));
        }
        if self.handpick_header.binding_changed || frame.input_changed {
            if let Ok(mut slot) = self.search_rail_query.lock() {
                *slot = None;
            }
        }
        if let Some(hit) = picked.filter(|_| {
            let active = self.local_account.context()
                .is_some_and(|account| account.is_active());
            if !active && !self.capturing_snapshot {
                crate::diagnostics::gui_events::record_gui_observation(
                    crate::diagnostics::gui_events::GuiDiagnosticOperation::HandpickNavigation,
                    crate::diagnostics::gui_events::GuiDiagnosticPhase::Rejected,
                );
            }
            active
        }) {
            self.open_hit(&hit);
            // Mechanical publication of a typed navigation intent, never an open/save receipt.
            if !self.capturing_snapshot {
                crate::diagnostics::gui_events::record_gui_observation(
                    crate::diagnostics::gui_events::GuiDiagnosticOperation::HandpickNavigation,
                    crate::diagnostics::gui_events::GuiDiagnosticPhase::Accepted,
                );
            }
            ctx.request_repaint();
        }

        // Preserve the public intent slot alongside the mounted result host.
        //   - Fire (Enter / Loom — AC-022-3: ONLY these fire) writes the parsed RailQuery intent.
        //   - Clear writes None back (AC-022-6).
        // Existing consumers retain the same typed intent.
        match frame.outcome {
            crate::search_rail::RailOutcome::Clear => {
                if let Ok(mut slot) = self.search_rail_query.lock() {
                    *slot = None;
                }
                ctx.request_repaint();
            }
            crate::search_rail::RailOutcome::Fire(query) => {
                if has_workspace {
                    if let Ok(mut slot) = self.search_rail_query.lock() {
                        *slot = Some(*query);
                    }
                    ctx.request_repaint();
                }
            }
            crate::search_rail::RailOutcome::None => {}
        }
    }

    /// Read-only view of the bottom drawer stash shelf (MT-023): tests assert card data + the open flag.
    pub fn drawer(&self) -> &crate::stash_shelf::DrawerStashShelf {
        &self.drawer
    }

    /// Drain any delivered drawer-card fetch result into the matching card, then render the MT-023 bottom
    /// drawer: the always-visible affordance tab (open or collapsed) plus — when open — the shelf panel
    /// ABOVE the rail with the four cards + the resize handle.
    ///
    /// PANEL ORDER (RISK-023-A): called AFTER [`drive_search_rail`](Self::drive_search_rail). In THIS
    /// codebase egui stacks bottom panels in registration order with the LATER panel ABOVE the earlier
    /// (the rail sits above the status bar because it registers after it), so registering the drawer
    /// AFTER the rail puts the drawer ABOVE the rail — its required position. This is the egui-correct
    /// order for this codebase; the contract's "drawer→rail→central" assumed the opposite egui
    /// convention (disclosed deviation — see stash_shelf module docs).
    fn drive_drawer(&mut self, ctx: &egui::Context) {
        // 1) Drain a delivered fetch result into the matching card (HBR-QUIET: the network already ran
        //    off the UI thread; this only reads the delivery cell + folds the result in).
        if let Ok(mut slot) = self.drawer_data_cell.lock() {
            if let Some((kind, result)) = slot.take() {
                // Map the backend-data kind to the shelf card kind.
                let card_kind = match kind {
                    crate::backend_client::DrawerDataKind::Agenda => {
                        crate::stash_shelf::DrawerCardKind::Agenda
                    }
                    crate::backend_client::DrawerDataKind::Lists => {
                        crate::stash_shelf::DrawerCardKind::Lists
                    }
                    crate::backend_client::DrawerDataKind::Notes => {
                        crate::stash_shelf::DrawerCardKind::Notes
                    }
                };
                if let Some(card) = self.drawer.card_mut(card_kind) {
                    card.apply_result(result);
                }
                ctx.request_repaint();
            }
        }

        // 2) Detect the closed→open transition (from ANY toggle surface) and fire the one-shot fetches
        //    ONCE (RISK-023-C: never per frame). Re-clamp the height to the window each frame so the
        //    drawer + rail + status bar can never collapse the CentralPanel (CONTROL-023-B).
        let open = self.bottom_drawer_open;
        if open && !self.drawer_prev_open {
            self.drawer_fetch_pending = true;
        }
        self.drawer_prev_open = open;
        if self.drawer_fetch_pending {
            self.drawer_fetch_pending = false;
            self.fire_drawer_fetches();
        }

        // 3) Theme tokens for the drawer.
        let palette = self.current_theme.palette();
        let colors = crate::stash_shelf::DrawerColors {
            panel_bg: palette.bg,
            card_bg: palette.surface,
            card_text: palette.text,
            muted_text: palette.text_subtle,
            badge_bg: palette.accent_soft,
            badge_text: palette.text,
            error_text: palette.error_text,
            affordance_bg: palette.raised_bg(),
            affordance_hover_bg: palette.accent_soft,
            affordance_text: palette.text,
            resize_idle: palette.divider_idle,
            resize_hover: palette.divider_hover,
        };

        // 3b) Drain a delivered card-action receipt (HBR-QUIET: the backend call already ran off the UI
        //     thread). MAJOR FIX (AC-024-4/5): the contract's card-removal (Stow) / leftmost-reorder (Pin)
        //     lifecycle assumes a per-block item list; the MT-023 drawer is FOUR FIXED TYPE cards
        //     (Agenda/Mail/Lists/Notes), so there is no per-item card to remove or reorder. The honest
        //     success effect for a TYPE card is FEEDBACK: on Ok, clear the affected card's error state, set
        //     a brief success indicator, and refresh the affected count (re-fire the open fetches so the
        //     badge reflects the mutation). On Err, surface the error and clear the success indicator
        //     (disclosed deviation — feedback + count refresh, not removal/reorder).
        if let Some(result) = self
            .drawer_action_cell
            .lock()
            .ok()
            .and_then(|mut s| s.take())
        {
            let kind = self.drawer_action_in_flight.take();
            match result {
                Ok(()) => {
                    self.drawer_action_error = None;
                    self.drawer_action_success = kind;
                    if let Some(card_kind) = kind {
                        // Set the card's success indicator + clear any stale error (success supersedes a
                        // prior failure). The brief "✓ Done" line is cleared on the next count refresh.
                        if let Some(card) = self.drawer.card_mut(card_kind) {
                            card.mark_action_succeeded();
                        }
                    }
                    // Refresh the affected counts: re-fire the open fetches so the badge reflects the
                    // mutation (e.g. a Discard lowers a count). Only meaningful while the drawer is open.
                    if self.bottom_drawer_open {
                        self.drawer.mark_data_cards_loading();
                        self.fire_drawer_fetches();
                    }
                }
                Err(msg) => {
                    self.drawer_action_error = Some(msg);
                    self.drawer_action_success = None;
                }
            }
            ctx.request_repaint();
        }

        // 4) The open drawer panel, registered ABOVE the rail (after it). Re-clamp height first so the
        //    exact_height never starves the CentralPanel (RISK-023-B). The 32px rail + ~24px status bar
        //    are the reserved-below budget.
        let mut card_event: Option<crate::stash_shelf::DrawerEvent> = None;
        let mut action_event: Option<crate::stash_shelf::DrawerCardActionEvent> = None;
        if open {
            let avail = ctx.available_rect().height();
            self.drawer.use_kept_height(ctx);
            self.drawer
                .clamp_height(avail, crate::search_rail::RAIL_HEIGHT + 24.0);
            let height = self.drawer.height;
            let drawer = &mut self.drawer;
            // ORDER: drawer -> rail -> central -- do not reorder. (egui registration order in THIS
            // codebase: the LATER bottom panel stacks ABOVE the earlier; the rail was registered in
            // drive_search_rail above, so registering the drawer here puts it ABOVE the rail.)
            let inner = egui::TopBottomPanel::bottom(crate::stash_shelf::DRAWER_PANEL_ID)
                .exact_height(height)
                .frame(egui::Frame::new().fill(colors.panel_bg))
                .show(ctx, |ui| drawer.show_open_panel(ui, colors))
                .inner;
            card_event = inner.nav;
            action_event = inner.action;
        }

        // 5) The affordance tab overlay — ALWAYS visible (open or collapsed — AC-023-1).
        if self.drawer.show_affordance(ctx, open, colors) {
            self.bottom_drawer_open = !self.bottom_drawer_open;
            ctx.request_repaint();
        }

        // 6) Apply a card click (AC-023-12): open the card's pane (Agenda/Lists/Notes) or show the Mail
        //    "Coming soon" tooltip (no navigation).
        if let Some(event) = card_event {
            match event {
                crate::stash_shelf::DrawerEvent::OpenCard(kind) => {
                    self.open_drawer_card_pane(kind);
                    ctx.request_repaint();
                }
                crate::stash_shelf::DrawerEvent::MailTooltip => {
                    // The hover tooltip is shown by the card itself; a click is a no-op navigation
                    // (AC-023-7) — Mail has no pane to open.
                    tracing::debug!(
                        "drawer: Mail card clicked — no backend / pane yet (Coming soon)"
                    );
                }
                crate::stash_shelf::DrawerEvent::ToggleOpen => {
                    self.bottom_drawer_open = !self.bottom_drawer_open;
                    ctx.request_repaint();
                }
            }
        }

        // 7) Apply a selected card ACTION (MT-024): dispatch the typed action through the action client
        //    (non-destructive persisting actions) or as a local intent / clipboard write (local actions).
        //    Selecting Discard does NOT dispatch — `apply_drawer_action` ARMS the confirm gate
        //    (`self.confirm_discard`) and the DELETE fires only from the confirm window's OK below
        //    (HBR-STOP / RISK-024-A / AC-024-11).
        if let Some(event) = action_event {
            self.apply_drawer_action(ctx, event);
            ctx.request_repaint();
        }

        // 8) HBR-STOP / RISK-024-A / CONTROL-024-A: while a Discard is armed, render the IN-APP
        //    "Confirm Discard" modal (HBR-QUIET — an egui::Window, never an OS dialog). OK dispatches the
        //    real DELETE; Cancel clears the arm with NO backend call.
        self.show_confirm_discard_window(ctx, colors);
    }

    /// Render the in-app "Confirm Discard" modal while a Discard is armed (HBR-STOP / RISK-024-A /
    /// AC-024-11 / CONTROL-024-A). This is the ONLY surface that can trigger the destructive DELETE: the
    /// menu's Discard item merely ARMS [`confirm_discard`](Self::confirm_discard); the actual
    /// [`crate::backend_client::DrawerActionClient::discard`] call happens in
    /// [`confirm_pending_discard`](Self::confirm_pending_discard) when OK is pressed. It is an
    /// `egui::Window` (HBR-QUIET — in-app, never a focus-stealing OS dialog). The OK/Cancel buttons carry
    /// stable AccessKit author_ids (`hsk.drawer.confirm.ok` / `.cancel`) so a swarm agent can drive the
    /// confirmation out-of-process; the window container carries `hsk.drawer.confirm.window`.
    fn show_confirm_discard_window(
        &mut self,
        ctx: &egui::Context,
        colors: crate::stash_shelf::DrawerColors,
    ) {
        if self.confirm_discard.is_none() {
            return;
        }
        let title = self
            .confirm_discard
            .as_ref()
            .map(|(_, t)| t.title.clone())
            .unwrap_or_default();
        let mut do_confirm = false;
        let mut do_cancel = false;
        egui::Window::new("Confirm Discard")
            .id(egui::Id::new("hsk.drawer.confirm.window"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                // A stable container author_id on the window body (Role::Group) so the modal itself is
                // addressable out-of-process by `hsk.drawer.confirm.window`.
                let window_id = ui.id().with("hsk.drawer.confirm.body");
                ui.ctx().accesskit_node_builder(window_id, |node| {
                    node.set_role(egui::accesskit::Role::Group);
                    node.set_author_id("hsk.drawer.confirm.window".to_owned());
                    node.set_label("Confirm Discard".to_owned());
                });
                ui.label(format!(
                    "Permanently delete \"{title}\"? This cannot be undone."
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    // OK = the single destructive trigger. A fixed-id button carrying the stable
                    // author_id `hsk.drawer.confirm.ok` (the codebase's fixed-id-button + node-builder
                    // pattern, so the interactive node and the named node are the SAME node).
                    if Self::confirm_button(
                        ui,
                        "Discard",
                        "hsk.drawer.confirm.ok",
                        colors.error_text,
                    ) {
                        do_confirm = true;
                    }
                    if Self::confirm_button(
                        ui,
                        "Cancel",
                        "hsk.drawer.confirm.cancel",
                        colors.card_text,
                    ) {
                        do_cancel = true;
                    }
                });
            });

        // The click closes the window: without the acknowledgement Argus records it as rejected.
        if do_confirm {
            if self.confirm_pending_discard(ctx) {
                crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, "hsk.drawer.confirm.ok");
            }
        } else if do_cancel {
            // Cancel: clear the arm with NO backend call (the destructive op never runs).
            self.confirm_discard = None;
            ctx.request_repaint();
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, "hsk.drawer.confirm.cancel");
        }
    }

    /// A confirm-window button: a labelled egui button carrying an explicit stable AccessKit author_id so
    /// the `assert_no_unnamed_interactive` gate is satisfied AND a swarm agent can address it
    /// out-of-process. Returns `true` when clicked.
    fn confirm_button(
        ui: &mut egui::Ui,
        label: &str,
        author_id: &'static str,
        text_color: egui::Color32,
    ) -> bool {
        let resp = ui.button(egui::RichText::new(label).color(text_color));
        let id = resp.id;
        let label_owned = label.to_owned();
        ui.ctx().accesskit_node_builder(id, move |node| {
            node.set_role(egui::accesskit::Role::Button);
            node.set_author_id(author_id.to_owned());
            node.set_label(label_owned.clone());
        });
        resp.clicked()
    }

    /// Dispatch the DESTRUCTIVE DELETE for the armed discard (HBR-STOP / RISK-024-A). This is the ONLY
    /// `DrawerActionClient::discard` call site, reached ONLY from the confirm window's OK. Clears the arm,
    /// then routes through the verified off-thread client (the dispatch -> client -> reqwest -> cell path
    /// is real). Returns `true` when a backend call was dispatched. A missing runtime/client surfaces a
    /// disclosed error (the honest-failure path) rather than panicking.
    fn confirm_pending_discard(&mut self, ctx: &egui::Context) -> bool {
        let Some((kind, t)) = self.confirm_discard.take() else {
            return false;
        };
        ctx.request_repaint();
        let Some(client) = self.drawer_action_client.clone() else {
            self.drawer_action_error =
                Some("Drawer actions unavailable (no backend runtime)".to_owned());
            return false;
        };
        // MT-153 C3: Loom routes run as the account record user; carry the current account session.
        let client = client.with_authenticated_context(self.local_account.context().cloned());
        self.drawer_action_error = None;
        // Attribute the delivered receipt to this card (MAJOR FIX AC-024-4/5 success feedback).
        self.drawer_action_in_flight = Some(kind);
        client.discard(
            &t.workspace_id,
            &t.block_id,
            self.drawer_action_cell.clone(),
        );
        true
    }

    /// Dispatch a confirmed drawer card action (MT-024). Persisting actions (Stow/Pin/Discard/
    /// AttachEvidence) route through the VERIFIED [`crate::backend_client::DrawerActionClient`] off the UI
    /// thread (genuinely CONSUMED here — the dispatch -> client -> reqwest -> cell path is real);
    /// Promote/SendToPane write a typed intent into the concurrency-safe `drawer_intents` (HBR-SWARM);
    /// CopyToPrompt writes the coder-prompt to the egui clipboard (no backend, headless-safe — no
    /// `arboard` dependency); ConvertArtifact is a disabled item and never reaches here. Returns `true`
    /// when a backend call was dispatched. Block-requiring actions with NO target are disabled in the
    /// menu, so a target is present whenever they reach here; this method still re-checks defensively.
    pub fn apply_drawer_action(
        &mut self,
        ctx: &egui::Context,
        event: crate::stash_shelf::DrawerCardActionEvent,
    ) -> bool {
        use crate::stash_shelf::DrawerCardAction as A;
        let target = event.target.clone();
        match event.action {
            // ── Local, no-backend actions ────────────────────────────────────────────────────────────
            A::CopyToPrompt => {
                if let Some(t) = &target {
                    // egui's native clipboard (the established codebase pattern — debug_console, project
                    // tree CopyPath). Headless-safe (no panic) and adds NO dependency, so it satisfies
                    // CONTROL-024-D's graceful-degradation intent better than the contract's `arboard`.
                    ctx.copy_text(t.coder_prompt());
                }
                false
            }
            A::Promote => {
                if let (Some(t), Ok(mut intents)) = (&target, self.drawer_intents.lock()) {
                    intents.promote_block_id = Some(t.block_id.clone());
                }
                false
            }
            A::SendToPane => {
                // Route to the active pane (the host owns pane selection). The MT-023 cards are TYPE
                // cards, so a per-block pane-PICKER popup is moot; the intent carries the destination the
                // host resolves. Disclosed deviation from the contract's secondary picker popup.
                let active_pane = self.active_pane_id();
                if let (Some(t), Ok(mut intents)) = (&target, self.drawer_intents.lock()) {
                    intents.send_to_pane = Some((t.block_id.clone(), active_pane));
                }
                false
            }
            A::ConvertArtifact => {
                // No backend surface exists to change a block's content_type (disclosed). The menu item
                // is disabled, so this branch is unreachable in normal flow; kept as an explicit no-op so
                // the match is exhaustive and a future wiring has a single obvious home.
                false
            }
            // ── Persisting, backend actions ──────────────────────────────────────────────────────────
            A::Stow | A::Pin | A::AttachEvidence | A::Discard => {
                let Some(t) = target else {
                    self.drawer_action_error = Some("This card has no block to act on".to_owned());
                    return false;
                };
                // HBR-STOP / RISK-024-A / AC-024-11 / CONTROL-024-A: a DESTRUCTIVE action
                // (`needs_confirm()` — only Discard, the irreversible DELETE) must NOT dispatch on
                // selection. ARM the in-app confirm gate instead: store the target so `drive_drawer`
                // renders the "Confirm Discard" `egui::Window`. The DELETE fires ONLY from that window's
                // OK button (see `confirm_pending_discard`). Selecting Discard here makes NO backend call.
                if event.action.needs_confirm() {
                    self.drawer_action_error = None;
                    self.confirm_discard = Some((event.kind, t));
                    return false;
                }
                // AC-024-9: Attach-evidence with no active job short-circuits with the contract message
                // BEFORE any client/runtime check — it must make NO backend call regardless of runtime.
                if event.action == A::AttachEvidence && self.active_job_id.is_none() {
                    self.drawer_action_error =
                        Some("No active job to attach evidence to".to_owned());
                    return false;
                }
                let Some(client) = self.drawer_action_client.clone() else {
                    self.drawer_action_error =
                        Some("Drawer actions unavailable (no backend runtime)".to_owned());
                    return false;
                };
                // MT-153 C3: Loom routes run as the account record user; carry the current account session.
                let client = client.with_authenticated_context(self.local_account.context().cloned());
                self.drawer_action_error = None;
                // Attribute the delivered receipt to this card so the receipt drain shows the success
                // indicator + refreshes the affected count (MAJOR FIX AC-024-4/5 success feedback).
                self.drawer_action_in_flight = Some(event.kind);
                let cell = self.drawer_action_cell.clone();
                match event.action {
                    A::Stow => {
                        client.stow(&t.workspace_id, &t.block_id, cell);
                        true
                    }
                    A::Pin => {
                        client.pin_to_top(&t.workspace_id, &t.block_id, cell);
                        true
                    }
                    A::AttachEvidence => {
                        // The no-job case was handled above; here a job is guaranteed present.
                        let job_id = self
                            .active_job_id
                            .clone()
                            .expect("active job checked above");
                        client.attach_evidence(
                            &t.workspace_id,
                            &t.block_id,
                            &t.title,
                            Some(&job_id),
                            cell,
                        );
                        true
                    }
                    // Discard returned early above via the `needs_confirm()` arm-gate (it ARMS the
                    // confirm window instead of dispatching); the real DELETE call site is
                    // `confirm_pending_discard`, reached only when the window's OK is pressed.
                    A::Discard => unreachable!(
                        "Discard is intercepted by the needs_confirm() gate before this match; the \
                         DELETE is dispatched only from confirm_pending_discard on OK"
                    ),
                    _ => unreachable!("outer match already narrowed to the persisting actions"),
                }
            }
        }
    }

    /// The active pane id the send-to-pane intent routes to (MT-024). Falls back to the first pane when
    /// there is no explicit active pane, and to a stable placeholder when no pane exists yet.
    fn active_pane_id(&self) -> String {
        self.tab_bar_states()
            .keys()
            .next()
            .map(|k| k.to_string())
            .unwrap_or_else(|| "pane-a".to_owned())
    }

    /// The most recent LOCAL drawer-action intents (MT-024, HBR-SWARM): Promote / Send-to-pane signals a
    /// swarm reader or test observes off the shared lock. Cloned snapshot.
    pub fn drawer_intents(&self) -> DrawerIntents {
        self.drawer_intents
            .lock()
            .map(|i| i.clone())
            .unwrap_or_default()
    }

    /// The last drawer card-action error (MT-024), surfaced to tests + the drawer debug state. `None`
    /// when the last action succeeded or none has run.
    pub fn drawer_action_error(&self) -> Option<&str> {
        self.drawer_action_error.as_deref()
    }

    /// The card kind whose last drawer action SUCCEEDED (MT-024 MAJOR FIX AC-024-4/5), readable by tests
    /// + the drawer debug state. `None` when the last action failed or none has run.
    pub fn drawer_action_success(&self) -> Option<crate::stash_shelf::DrawerCardKind> {
        self.drawer_action_success
    }

    /// Fire the three one-shot off-thread drawer-card fetches (Agenda/Lists/Notes) against the verified
    /// backend, marking those cards as loading. Mail makes NO call (AC-023-7). A no-op (no loading flap)
    /// when there is no workspace (all cards then show their "No workspace" pre-fetch state) or no runtime
    /// (the headless shell has no client).
    fn fire_drawer_fetches(&mut self) {
        let workspace_id = self.active_project_id.clone();
        if workspace_id.is_empty() {
            // No workspace: show a "No workspace" state on the data cards, badge 0 (contract).
            for kind in [
                crate::stash_shelf::DrawerCardKind::Agenda,
                crate::stash_shelf::DrawerCardKind::Lists,
                crate::stash_shelf::DrawerCardKind::Notes,
            ] {
                if let Some(card) = self.drawer.card_mut(kind) {
                    card.loading = false;
                    card.badge_count = 0;
                    card.subtitle = "No workspace".to_owned();
                    card.error = None;
                }
            }
            return;
        }
        let Some(client) = self.drawer_data_client.clone() else {
            return;
        };
        // MT-153 C3: Loom routes run as the account record user; carry the current account session.
        let client = client.with_authenticated_context(self.local_account.context().cloned());
        self.drawer.mark_data_cards_loading();
        let cell = self.drawer_data_cell.clone();
        client.fetch_agenda(&workspace_id, &today_utc_ymd(), cell.clone());
        client.fetch_count(
            &workspace_id,
            crate::backend_client::DrawerDataKind::Lists,
            cell.clone(),
        );
        client.fetch_count(
            &workspace_id,
            crate::backend_client::DrawerDataKind::Notes,
            cell,
        );
    }

    /// Open the pane a drawer card links to (AC-023-12): Agenda -> the daily-journal pane, Lists -> the
    /// block-collections pane, Notes -> the Notes pane. Routes through the same
    /// `open_content_on_active_pane` primitive the command palette / menu navigation use, so the card
    /// opens a REAL pane (not a fake nav).
    fn open_drawer_card_pane(&mut self, kind: crate::stash_shelf::DrawerCardKind) -> bool {
        use crate::stash_shelf::DrawerCardKind;
        match kind {
            DrawerCardKind::Agenda => {
                self.open_content_on_active_pane(PaneType::LoomDailyJournal, None)
            }
            DrawerCardKind::Lists => {
                self.open_content_on_active_pane(Self::block_collections_pane_type(), None)
            }
            DrawerCardKind::Notes => {
                self.open_content_on_active_pane(PaneType::LoomWikiPage, None)
            }
            // Mail has no pane (handled as a tooltip upstream); never routed here.
            DrawerCardKind::Mail => false,
        }
    }

    /// Whether the settings overlay is requested open (MT-015 HELP menu; overlay UI is MT-018).
    pub fn settings_open(&self) -> bool {
        self.settings_open
    }

    /// The monotonic open generation of the settings dialog (MT-018). The dialog resets its transient
    /// state when this changes; exposed for tests that assert a re-open bumps the counter.
    pub fn settings_open_count(&self) -> u64 {
        self.settings_open_count
    }

    /// Open the settings dialog (MT-018), bumping the open generation so the overlay reseeds its query +
    /// keybinding drafts on this open. Idempotent while already open (a second open does NOT bump the
    /// generation, so it does not wipe an in-progress draft). The HELP menu, the palette `settings.open`
    /// action, and tests all route through here. Fires the one-shot settings LOAD on open.
    pub fn open_settings(&mut self) {
        if !self.settings_open {
            self.invalidate_cloud_host();
            self.clear_cloud_edit_state();
            self.cloud_access_refresh_pending = true;
            self.settings_open = true;
            self.swarm_concurrency_refresh_pending = true;
            self.settings_diagnostics_force_open = self.backend_is_down();
            self.settings_open_count = self.settings_open_count.wrapping_add(1);
            self.settings_snapshot_query.clear();
            // Reload the persisted settings on open so the dialog reflects the durable state (and so a
            // SurrealDB round-trip restart shows the saved theme — PT6). Cleared after the load dispatches.
            self.settings.state.reload();
        }
    }

    /// Close the settings dialog (MT-018). On close, FLUSH any pending debounced save IMMEDIATELY
    /// (red-team MC2) so a fast change-then-close never loses the change. Safe to call when already
    /// closed.
    pub fn close_settings(&mut self) {
        if let Some(owner)=&self.kumihimo_host {owner.lock().unwrap_or_else(|error|error.into_inner()).retire_settings();}
        self.engine_profiles.exit();
        self.engine_profiles_response=None;
        let _=self.engine_profiles.take_orphaned();

        if self.settings_open { self.invalidate_cloud_host(); }
        self.clear_cloud_edit_state();
        self.settings_detached_context=None;
        self.settings_detached = false;
        self.settings_detached_exit_pending = None;
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
            &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
        self.settings_open = false;
        self.settings_diagnostics_force_open = false;
        self.settings_snapshot_query.clear();
        self.settings.state.save_now(Instant::now());
    }

    /// The live, persisted workspace settings (MT-018), for tests + the dialog. Backs the in-memory
    /// theme/view_mode flags where they map.
    pub fn cloud_models(&self) -> &crate::settings_dialog::CloudModelsSettingsState {
        &self.cloud_models
    }

    fn clear_cloud_edit_state(&mut self) {
        if let Some(ctx) = self
            .settings_effect_context
            .as_ref()
            .or(self.settings_detached_context.as_ref())
            .or(self.frame_ctx.as_ref())
        {
            crate::settings_dialog::clear_cloud_key_state(ctx, &mut self.cloud_models);
        } else {
            self.cloud_models.clear_key_drafts();
            self.cloud_models.clear_login_input();
        }
    }

    fn ack_cloud_action(&self, author: &str) {
        if let Some(ctx) = self
            .settings_effect_context
            .as_ref()
            .or(self.frame_ctx.as_ref())
        {
            crate::mcp::argus::acknowledge_action_effect(ctx, author);
        }
    }

    /// [`Self::ack_cloud_action`] for a click whose applied effect removes its own control.
    fn ack_cloud_transition(&self, author: &str) {
        if let Some(ctx) = self
            .settings_effect_context
            .as_ref()
            .or(self.frame_ctx.as_ref())
        {
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, author);
        }
    }

    pub fn settings_detached(&self) -> bool {
        self.settings_detached
    }

    pub fn detach_settings(&mut self) -> bool {
        if !self.settings_open || self.settings_detached {
            return false;
        }
        self.invalidate_cloud_host();
        self.clear_cloud_edit_state();
        self.settings_detached = true;
        self.ack_cloud_transition(crate::settings_dialog::SETTINGS_POPOUT_AUTHOR_ID);
        true
    }

    pub fn redock_settings(&mut self) -> bool {
        if !self.settings_open || !self.settings_detached {
            return false;
        }
        if let Some(owner)=&self.kumihimo_host {owner.lock().unwrap_or_else(|error|error.into_inner()).retire_settings();}
        self.invalidate_cloud_host();
        self.clear_cloud_edit_state();
        self.settings_detached_context=None;
        self.settings_detached = false;
        self.settings_detached_exit_pending = None;
        self.mcp_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unregister(&crate::popout_window::argus_window_id(
                crate::settings_dialog::SETTINGS_POPOUT_KEY,
            ));
        true
    }

    fn remember_uncertain_login_owner(&mut self, epoch: u64, panel: u64, provider: &str, session: Option<&str>) {
        if let Some(owner) = self.cloud_uncertain_login_owners.iter_mut().find(|owner| owner.0 == epoch && owner.1 == panel && owner.2 == provider) {
            if let Some(session) = session { owner.3 = Some(session.to_owned()); }
        } else { self.cloud_uncertain_login_owners.push((epoch, panel, provider.to_owned(), session.map(str::to_owned))); }
    }

    fn retain_unconfirmed_cloud_login(&mut self) {
        if let Some((provider, session)) = self.cloud_models.login_panel()
            .filter(|p| !p.state.is_terminal() && (self.cloud_cli_start_in_flight || !p.session_id.is_empty()))
            .map(|p| (p.provider.clone(), (!p.session_id.is_empty()).then(|| p.session_id.clone()))) {
            self.remember_uncertain_login_owner(self.cloud_epoch, self.cloud_panel_generation, &provider, session.as_deref());
        }
    }

    fn invalidate_cloud_host(&mut self) {
        self.cloud_host_generation = self.cloud_host_generation.wrapping_add(1);
        self.cloud_access_refresh_pending = true;
    }

    fn cancel_stale_cli_start(&mut self, old: &crate::backend_client::CloudAccessBinding, session: &str) {
        if old.session.is_empty() && matches!(old.provider.as_str(), "claude_code" | "codex") {
            self.remember_uncertain_login_owner(old.epoch, old.panel, &old.provider, Some(session));
        }
        if old.host == self.cloud_host_generation || !old.session.is_empty()
            || old.epoch != self.cloud_epoch || old.panel != self.cloud_panel_generation
            || old.revision != self.cloud_revisions.get(&old.provider).copied().unwrap_or(0)
            || !self.cloud_models.login_panel().is_some_and(|p| p.provider == old.provider && p.session_id.is_empty()) {
            return;
        }
        let account_matches = match (&old.account, self.local_account.context()) {
            (Some(old), Some(current)) => Arc::ptr_eq(old, current) && old.is_active(),
            _ => false,
        };
        if !account_matches { return; }
        let (Some(client), Some(handle)) = (self.cloud_access_client.clone(), self.runtime_handle.clone()) else { return; };
        let binding = self.cloud_binding(&old.provider);
        let provider = old.provider.clone();
        let session = session.to_owned();
        let cell = self.cloud_access_cell.clone();
        self.cloud_cli_start_in_flight = false;
        self.cloud_models.set_login_error("Settings changed; the previous login is being stopped.");
        handle.spawn(async move {
            let delivery = match client.cancel_cli_login(&session).await {
                Ok(snapshot) if snapshot.session_id == session => crate::backend_client::CloudAccessDelivery::LoginSession { provider, snapshot },
                _ => crate::backend_client::CloudAccessDelivery::LoginError { provider, message: "Could not confirm the previous login stopped.".to_owned() },
            };
            if let Ok(mut queue) = cell.lock() { queue.push((binding, delivery)); }
        });
    }

    fn cloud_binding(&self, provider: &str) -> crate::backend_client::CloudAccessBinding {
        crate::backend_client::CloudAccessBinding {
            account: self.local_account.context().cloned(),
            epoch: self.cloud_epoch,
            panel: self.cloud_panel_generation,
            host: self.cloud_host_generation,
            provider: provider.to_owned(),
            revision: self.cloud_revisions.get(provider).copied().unwrap_or(0),
            session: self
                .cloud_models
                .login_panel()
                .filter(|p| p.provider == provider)
                .map(|p| p.session_id.clone())
                .unwrap_or_default(),
        }
    }

    fn cloud_binding_is_current(
        &self,
        binding: &crate::backend_client::CloudAccessBinding,
    ) -> bool {
        let account_matches = match (&binding.account, self.local_account.context()) {
            (Some(old), Some(current)) => Arc::ptr_eq(old, current) && old.is_active(),
            _ => false,
        };
        account_matches
            && binding.epoch == self.cloud_epoch
            && binding.host == self.cloud_host_generation
            && binding.revision
                == self
                    .cloud_revisions
                    .get(&binding.provider)
                    .copied()
                    .unwrap_or(0)
            && (!matches!(binding.provider.as_str(), "claude_code" | "codex")
                || (binding.panel == self.cloud_panel_generation
                    && self.cloud_models.login_panel().is_some_and(|p| {
                        p.provider == binding.provider && p.session_id == binding.session
                    })))
    }

    fn advance_cloud_revision(&mut self, provider: &str) {
        let revision = self.cloud_revisions.entry(provider.to_owned()).or_default();
        *revision = revision.wrapping_add(1);
        // A mutation invalidates an older enumeration of all providers.
        if !provider.is_empty() {
            let revision = self.cloud_revisions.entry(String::new()).or_default();
            *revision = revision.wrapping_add(1);
        }
    }

    fn dispatch_cloud_byok(&mut self, provider: &str, save: bool) -> bool {
        if !matches!(provider, "anthropic" | "openai") {
            return false;
        }
        if save && self.cloud_models.key_draft_is_empty(provider) {
            self.clear_cloud_edit_state();
            self.cloud_models
                .set_message(provider, "Enter an API key first.");
            return false;
        }
        let key = self.cloud_models.take_key_draft(provider);
        self.clear_cloud_edit_state();
        let (Some(client), Some(handle)) = (
            self.cloud_access_client.clone(),
            self.runtime_handle.clone(),
        ) else {
            self.cloud_models
                .set_message(provider, "Backend not reachable — no key changed.");
            return false;
        };
        if !self
            .local_account.context()
            .is_some_and(|a| a.is_active())
        {
            self.cloud_models
                .set_message(provider, "Account login required — no key changed.");
            return false;
        }
        self.advance_cloud_revision(provider);
        let binding = self.cloud_binding(provider);
        let provider = provider.to_owned();
        let cell = self.cloud_access_cell.clone();
        self.cloud_models
            .set_message(&provider, if save { "Saving…" } else { "Removing…" });
        handle.spawn(async move {
            let result = if save {
                client.store_key(&provider, key).await
            } else {
                drop(key);
                client.remove_key(&provider).await
            };
            let (message, snapshot) = match result {
                Ok(()) => (
                    if save {
                        "Saved — key stored in the OS keychain."
                    } else {
                        "Removed."
                    }
                    .to_owned(),
                    client.enumerate().await.ok(),
                ),
                Err(_) => (
                    if save {
                        "Save failed — backend unavailable or request rejected."
                    } else {
                        "Remove failed — backend unavailable or request rejected."
                    }
                    .to_owned(),
                    None,
                ),
            };
            if let Ok(mut queue) = cell.lock() {
                queue.push((
                    binding,
                    crate::backend_client::CloudAccessDelivery::OpResult {
                        provider,
                        message,
                        snapshot,
                    },
                ));
            }
        });
        true
    }

    fn launch_cli_bridge_login(&mut self, provider: &str) -> bool {
        if !matches!(provider, "claude_code" | "codex") {
            return false;
        }
        // A live login must be stopped or finish before another replaces its owner.
        if self.cloud_models.login_panel().is_some_and(|p| {
            !p.state.is_terminal() && !(p.session_id.is_empty() && p.error.is_some())
        }) {
            return false;
        }
        self.clear_cloud_edit_state();
        self.cloud_panel_generation = self.cloud_panel_generation.wrapping_add(1);
        let label = self
            .cloud_models
            .snapshot()
            .cli_bridge
            .iter()
            .find(|r| r.provider == provider)
            .map(|r| r.label.clone())
            .unwrap_or_else(|| provider.to_owned());
        self.cloud_login_cancel_pending = None;
        self.cloud_models.open_login_panel(provider, &label);
        let (Some(client), Some(handle)) = (
            self.cloud_access_client.clone(),
            self.runtime_handle.clone(),
        ) else {
            self.cloud_models
                .set_login_error("Backend not reachable — login not started.");
            return false;
        };
        if !self
            .local_account.context()
            .is_some_and(|a| a.is_active())
        {
            self.cloud_models
                .set_login_error("Account login required — login not started.");
            return false;
        }
        self.advance_cloud_revision(provider);
        let binding = self.cloud_binding(provider);
        let provider = provider.to_owned();
        let cell = self.cloud_access_cell.clone();
        self.cloud_cli_start_in_flight = true;
        handle.spawn(async move {
            let delivery = match client.launch_cli_login(&provider).await {
                Ok(snapshot) => crate::backend_client::CloudAccessDelivery::LoginSession { provider, snapshot },
                Err(_) => crate::backend_client::CloudAccessDelivery::LoginError { provider, message: "Could not start the official login — backend unavailable or request rejected.".to_owned() },
            };
            if let Ok(mut queue) = cell.lock() { queue.push((binding, delivery)); }
        });
        true
    }

    fn dispatch_cli_login(&mut self, provider: &str, input: Option<String>, cancel: bool) -> bool {
        let input = input.map(zeroize::Zeroizing::new);
        self.clear_cloud_edit_state();
        if cancel
            && self.cloud_models.login_panel().is_some_and(|p| {
                p.provider == provider
                    && p.session_id.is_empty()
                    && !p.state.is_terminal()
                    && p.error.is_none()
            })
        {
            self.cloud_login_cancel_pending =
                Some((self.cloud_panel_generation, provider.to_owned()));
            self.cloud_models.set_message(
                provider,
                "Stop requested — waiting for the backend session identifier.",
            );
            return true;
        }
        let Some(session) = self
            .cloud_models
            .login_panel()
            .filter(|p| {
                p.provider == provider && !p.session_id.is_empty() && !p.state.is_terminal()
            })
            .map(|p| p.session_id.clone())
        else {
            self.cloud_models
                .set_login_error("No live login session to answer or stop.");
            return false;
        };
        let (Some(client), Some(handle)) = (
            self.cloud_access_client.clone(),
            self.runtime_handle.clone(),
        ) else {
            return false;
        };
        if !self
            .local_account.context()
            .is_some_and(|a| a.is_active())
        {
            return false;
        }
        self.advance_cloud_revision(provider);
        let binding = self.cloud_binding(provider);
        let provider = provider.to_owned();
        let cell = self.cloud_access_cell.clone();
        handle.spawn(async move {
            let result = if cancel {
                client.cancel_cli_login(&session).await
            } else if let Some(input) = input.as_ref() {
                client.send_cli_login_input(&session, input).await
            } else {
                return;
            };
            let delivery = match result {
                Ok(snapshot) => {
                    crate::backend_client::CloudAccessDelivery::LoginSession { provider, snapshot }
                }
                Err(_) => crate::backend_client::CloudAccessDelivery::LoginError {
                    provider,
                    message: "Login request failed — backend unavailable or request rejected."
                        .to_owned(),
                },
            };
            if let Ok(mut queue) = cell.lock() {
                queue.push((binding, delivery));
            }
        });
        true
    }

    fn request_swarm_concurrency(&mut self, desired: Option<usize>) {
        self.swarm_concurrency_poll_after = None;
        self.swarm_concurrency_refresh_pending = false;
        self.swarm_concurrency_epoch = self.swarm_concurrency_epoch.wrapping_add(1);
        self.swarm_concurrency_pending = None;
        let Some(account) = self.local_account.context().cloned().filter(|account| account.is_active()) else {
            self.swarm_model_sessions.snapshot = None;
            self.swarm_model_sessions.updating = false;
            self.swarm_model_sessions.error = Some("Account login required".to_owned());
            return;
        };
        let Some(handle) = self.runtime_handle.clone() else {
            self.swarm_model_sessions.updating = false;
            self.swarm_model_sessions.error = Some("Backend unavailable".to_owned());
            return;
        };
        let cell = Arc::new(Mutex::new(Vec::new()));
        let client = crate::backend_client::OperatorChatClient::new(&self.rich_doc_base_url, handle)
            .with_authenticated_context(Some(account.clone()));
        self.swarm_model_sessions.updating = true;
        self.swarm_model_sessions.error = None;
        if let Some(desired) = desired {
            client.set_swarm_concurrency(desired.max(1), cell.clone());
        } else {
            client.fetch_swarm_concurrency(cell.clone());
        }
        self.swarm_concurrency_pending = Some((self.swarm_concurrency_epoch, self.active_project_id.clone(), account, cell));
    }

    fn pump_swarm_concurrency(&mut self, ctx: &egui::Context) {
        if let Some((epoch, workspace, account, cell)) = self.swarm_concurrency_pending.as_ref() {
            let current = *epoch == self.swarm_concurrency_epoch
                && workspace == &self.active_project_id
                && account.is_active()
                && self.local_account.context().is_some_and(|current| Arc::ptr_eq(current, account));
            if !current {
                self.swarm_concurrency_pending = None;
                self.swarm_model_sessions = crate::settings_dialog::SwarmModelSessionsSettingsState::default();
                self.swarm_concurrency_refresh_pending = true;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                let delivered = cell.try_lock().ok().and_then(|mut queue| queue.pop());
                if let Some(result) = delivered {
                    self.swarm_concurrency_pending = None;
                    self.swarm_model_sessions.updating = false;
                    match result {
                        Ok(snapshot) => {
                            self.swarm_concurrency_poll_after = (!snapshot.fully_applied)
                                .then(|| std::time::Instant::now() + std::time::Duration::from_millis(500));
                            self.swarm_model_sessions.snapshot = Some(snapshot);
                            self.swarm_model_sessions.error = None;
                        }
                        Err(error) => self.swarm_model_sessions.error = Some(error),
                    }
                    ctx.request_repaint();
                }
            }
        }
        if self.settings_open && self.swarm_concurrency_refresh_pending
            && self.swarm_concurrency_pending.is_none()
            && !self.settings.state.is_document_busy()
        {
            self.request_swarm_concurrency(self.settings.state.current.swarm_model_sessions_max_concurrent);
        } else if self.settings_open && self.swarm_concurrency_pending.is_none() {
            if let Some(after) = self.swarm_concurrency_poll_after {
                let now = std::time::Instant::now();
                if now >= after {
                    self.request_swarm_concurrency(None);
                } else {
                    ctx.request_repaint_after(after - now);
                }
            }
        }
    }

    fn pump_cloud_access(&mut self, ctx: &egui::Context) {
        let deliveries = self
            .cloud_access_cell
            .try_lock()
            .ok()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for (binding, delivery) in deliveries {
            if !self.cloud_binding_is_current(&binding) {
                if let crate::backend_client::CloudAccessDelivery::LoginSession { snapshot, .. } = delivery {
                    self.cancel_stale_cli_start(&binding, &snapshot.session_id);
                }
                continue;
            }
            match delivery {
                crate::backend_client::CloudAccessDelivery::Snapshot(snapshot) => {
                    self.cloud_models.set_snapshot(snapshot)
                }
                crate::backend_client::CloudAccessDelivery::SnapshotUnavailable => {
                    self.cloud_models.set_unavailable()
                }
                crate::backend_client::CloudAccessDelivery::OpResult {
                    provider,
                    message,
                    snapshot,
                } => {
                    self.cloud_models.set_message(&provider, message);
                    // Re-enumerate instead of applying an operation's stale whole-provider response.
                    if snapshot.is_some() {
                        self.cloud_access_refresh_pending = true;
                    }
                }
                crate::backend_client::CloudAccessDelivery::LoginSession { snapshot, .. } => {
                    if !binding.session.is_empty() && snapshot.session_id != binding.session {
                        self.cloud_models
                            .set_login_error("CLI login receipt session mismatch.");
                        continue;
                    }
                    if binding.session.is_empty() { self.cloud_cli_start_in_flight = false; }
                    if snapshot.state.is_terminal() {
                        self.cloud_uncertain_login_owners.retain(|owner| !(owner.0 == binding.epoch
                            && owner.1 == binding.panel && owner.2 == binding.provider
                            && owner.3.as_deref() == Some(snapshot.session_id.as_str())));
                    }
                    self.cloud_models.apply_login_snapshot(
                        &snapshot.session_id,
                        snapshot.state,
                        snapshot.transcript,
                    );
                    if self.cloud_login_cancel_pending.as_ref().is_some_and(
                        |(generation, provider)| {
                            *generation == binding.panel && provider == &binding.provider
                        },
                    ) {
                        self.cloud_login_cancel_pending = None;
                        self.dispatch_cli_login(&binding.provider, None, true);
                    }
                    if snapshot.state.is_terminal() {
                        self.cloud_access_refresh_pending = true;
                    }
                }
                crate::backend_client::CloudAccessDelivery::LoginError { message, .. } => {
                    self.cloud_models.set_login_error(message);
                    if binding.session.is_empty() {
                        if self.cloud_cli_start_in_flight {
                            self.remember_uncertain_login_owner(binding.epoch, binding.panel, &binding.provider, None);
                        }
                        self.cloud_cli_start_in_flight = false;
                        self.cloud_login_cancel_pending = None;
                    }
                }
            }
            ctx.request_repaint();
        }
        let (Some(client), Some(handle)) = (
            self.cloud_access_client.clone(),
            self.runtime_handle.clone(),
        ) else {
            return;
        };
        if !self
            .local_account.context()
            .is_some_and(|a| a.is_active())
        {
            return;
        }
        if self.cloud_access_refresh_pending
            && !self
                .cloud_refresh_in_flight
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            self.cloud_access_refresh_pending = false;
            let binding = self.cloud_binding("");
            let cell = self.cloud_access_cell.clone();
            let guard = self.cloud_refresh_in_flight.clone();
            let client = client.clone();
            let repaint = ctx.clone();
            handle.spawn(async move {
                let delivery = match client.enumerate().await {
                    Ok(snapshot) => crate::backend_client::CloudAccessDelivery::Snapshot(snapshot),
                    Err(_) => crate::backend_client::CloudAccessDelivery::SnapshotUnavailable,
                };
                if let Ok(mut queue) = cell.lock() {
                    queue.push((binding, delivery));
                }
                guard.store(false, std::sync::atomic::Ordering::Release);
                repaint.request_repaint();
            });
        }
        if self.settings_open
            && self
                .cloud_models
                .login_panel()
                .is_some_and(|p| !p.state.is_terminal() && !p.session_id.is_empty())
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
            if !self
                .cli_login_poll_in_flight
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                let provider = self.cloud_models.login_panel().unwrap().provider.clone();
                let binding = self.cloud_binding(&provider);
                let session = binding.session.clone();
                let cell = self.cloud_access_cell.clone();
                let guard = self.cli_login_poll_in_flight.clone();
                let repaint = ctx.clone();
                handle.spawn(async move {
                    let delivery = match client.poll_cli_login(&session).await {
                        Ok(snapshot) => crate::backend_client::CloudAccessDelivery::LoginSession {
                            provider,
                            snapshot,
                        },
                        Err(_) => crate::backend_client::CloudAccessDelivery::LoginError {
                            provider,
                            message: "Login session unavailable.".to_owned(),
                        },
                    };
                    if let Ok(mut queue) = cell.lock() {
                        queue.push((binding, delivery));
                    }
                    guard.store(false, std::sync::atomic::Ordering::Release);
                    repaint.request_repaint();
                });
            }
        }
    }

    pub fn workspace_settings(&self) -> &handshake_app_state_settings::model::WorkspaceSettingsState {
        &self.settings.state.current
    }

    /// WP-KERNEL-012 MT-072: push the persisted [`EditorPrefs`](handshake_app_state_settings::model::EditorPrefs)
    /// into the LIVE MT-079-mounted code panel so a Settings edit takes effect on the running editor in
    /// the SAME frame (not just persisted). Reuses the panel's existing `&self` interior-mutability slots
    /// (no panel.rs edit, no parallel state):
    /// - `tab_size` + `insert_spaces` -> [`CodeEditorPanel::set_indent_settings`];
    /// - `render_whitespace` (full None/Boundary/All mode, MT-035) -> [`CodeEditorPanel::set_render_whitespace_mode`];
    /// - `minimap_enabled` / `sticky_scroll` / `line_numbers` (MT-035) -> `set_show_minimap` /
    ///   `set_sticky_scroll_enabled` / `set_line_numbers_enabled`;
    /// - `word_wrap` -> [`CodeEditorPanel::set_wrap_enabled`] + [`CodeEditorPanel::set_wrap_column`]
    ///   (`Off` => disabled; `On` => enabled, viewport-edge wrap; `BoundedColumn(n)` => enabled at `n`).
    ///
    /// WP-KERNEL-012 wave-6 (S6 item 3): `editor_font_size` AND the Custom `syntax_palette` are now
    /// applied live. `editor_font_size` -> [`CodeEditorPanel::set_font_size`] resizes the running code
    /// editor body (row height + glyphs), gutter line numbers, and fold glyphs, while
    /// [`RichEditorState::set_editor_font_size`] resizes rich document body/layout text with no restart;
    /// the Custom `syntax_palette` ->
    /// [`CodeEditorPanel::set_syntax_palette`] routes the highlight-run colors through the live
    /// [`resolve_scope_color`](crate::code_editor::resolve_scope_color) resolver so a Custom swatch edit
    /// repaints the running code editor and minimap syntax rows.
    fn sync_editor_prefs_to_panel(&self) {
        use handshake_app_state_settings::model::WordWrapMode;
        let prefs = &self.settings.state.current.editor_prefs;
        for panel in self.editor_mounts.code_documents.panels() {
            panel.set_indent_settings(prefs.tab_size as usize, prefs.insert_spaces);
            // MT-035: thread the FULL None/Boundary/All render-whitespace mode (fixing the prior lossiness that
            // collapsed Boundary and All to a single bool via `draws_whitespace()`).
            panel.set_render_whitespace_mode(prefs.render_whitespace);
            panel.set_show_minimap(prefs.minimap_enabled);
            panel.set_sticky_scroll_enabled(prefs.sticky_scroll);
            panel.set_line_numbers_enabled(prefs.line_numbers);
            panel.set_font_size(prefs.editor_font_size);
            panel.set_syntax_palette(self.settings.state.current.syntax_palette.clone());
            panel.set_line_height(prefs.line_height);
            panel.set_bracket_matching_enabled(prefs.bracket_matching);
            panel.set_indent_guides_enabled(prefs.indent_guides);
            match prefs.word_wrap {
                WordWrapMode::Off => {
                    panel.set_wrap_enabled(false);
                    panel.set_wrap_column(None);
                }
                WordWrapMode::On => {
                    panel.set_wrap_enabled(true);
                    panel.set_wrap_column(None);
                }
                WordWrapMode::BoundedColumn(col) => {
                    panel.set_wrap_enabled(true);
                    panel.set_wrap_column(Some(col as usize));
                }
            }
        }
        for rich_state in self.editor_mounts.rich_documents.states() {
            let mut rich_state = rich_state.lock().unwrap_or_else(|e| e.into_inner());
            rich_state.set_editor_font_size(prefs.editor_font_size);
            // MT-035 wave-7: seed every mounted rich document's reading-mode default so tab isolation
            // does not make settings apply only to whichever note happened to be active.
            rich_state.set_reading_mode_default(prefs.reading_mode_default);
        }
    }

    /// WP-KERNEL-012 MT-072 Fix 3 (MT-054 wrap-persistence closeout): the mounted code panel's Alt+Z
    /// shortcut / visible "Wrap" button / `editor-wrap-toggle` AccessKit node flip ONLY the panel-local
    /// `wrap_config` (via `toggle_wrap`), never `editor_prefs`. Called once per frame (after the pane host
    /// so a same-frame Alt+Z is captured), this pulls a pending USER wrap toggle off the panel and writes it
    /// back into the persisted `editor_prefs.word_wrap`, then schedules the SAME debounced PUT every other
    /// editor-pref change uses — so Alt+Z persists across restart.
    ///
    /// No clobber / no ping-pong: because `editor_prefs` now equals the panel state, a subsequent
    /// [`sync_editor_prefs_to_panel`](Self::sync_editor_prefs_to_panel) (prefs->panel) is a no-op and cannot
    /// revert the just-made toggle; and a prefs->panel `set_wrap_enabled` push never sets the user flag, so
    /// this is a one-way user->prefs write while an external Settings change still flows prefs->panel
    /// normally. The panel's live `wrap_column` is mirrored so an Alt+Z toggle preserves a configured
    /// bounded column instead of flattening it to viewport-edge wrap.
    fn drain_editor_wrap_toggle(&mut self) {
        use handshake_app_state_settings::model::WordWrapMode;
        let panel = self.active_mounted_code_panel();
        let Some(enabled) = panel.take_user_wrap_toggle() else {
            return;
        };
        let new_mode = if enabled {
            match panel.wrap_config().wrap_column {
                Some(col) => WordWrapMode::BoundedColumn(col.min(u16::MAX as usize) as u16),
                None => WordWrapMode::On,
            }
        } else {
            WordWrapMode::Off
        };
        if self.settings.state.current.editor_prefs.word_wrap != new_mode {
            let before = self.settings.state.current.editor_prefs;
            self.settings.state.current.editor_prefs.word_wrap = new_mode;
            self.settings.state.write_editor_prefs(&before);
            self.settings.state.changed(Instant::now());
        }
    }

    /// The minimap button of a code pane is the same choice as the preference: write it there.
    fn drain_editor_minimap_toggle(&mut self) {
        let toggled = self.editor_mounts.code_documents.panels().into_iter()
            .find_map(|panel| panel.take_user_minimap_toggle());
        let Some(shown) = toggled else {
            return;
        };
        let before = self.settings.state.current.editor_prefs;
        if before.minimap_enabled != shown {
            self.settings.state.current.editor_prefs.minimap_enabled = shown;
            self.settings.state.write_editor_prefs(&before);
            self.settings.state.changed(Instant::now());
            // The other code panes follow.
            self.sync_editor_prefs_to_panel();
        }
    }

    /// WP-KERNEL-012 MT-072: rebind both LIVE editor keymaps from the persisted `editor_keybindings`
    /// overrides so a custom binding overrides the default on the running editor (AC-005 live side),
    /// not only in the Settings table. The code side reuses the existing override-application path:
    /// the `code.`-prefixed overrides are projected into a [`KeymapSettings`] (bare action name + chord)
    /// and applied via the panel's [`CodeEditorPanel::reload_keymap_from_settings`] — the SAME seam the
    /// `~/.handshake/keymap.json` reload uses. The rich side projects `rich.` overrides into the mounted
    /// [`RichEditorState`](crate::rich_editor::renderer::rich_editor_widget::RichEditorState) runtime
    /// map. Invalid persisted rich chords keep their working default and emit a warning, never a panic.
    fn sync_editor_keymap_to_panel(&self) {
        use handshake_code_editor_text_input::keymap_settings::{KeymapOverride, KeymapSettings};
        use crate::settings_editor_section::CODE_ACTION_ID_PREFIX;
        let overrides = self.settings.state.current
            .editor_keybindings
            .iter()
            .filter_map(|kb| {
                kb.action_id
                    .strip_prefix(CODE_ACTION_ID_PREFIX)
                    .map(|bare| KeymapOverride {
                        action: bare.to_owned(),
                        chord: kb.chord.clone(),
                    })
            })
            .collect();
        let settings = KeymapSettings { overrides };
        // `from_settings` layers the overrides over the VS Code defaults, so clearing an override and
        // re-syncing reverts that action to its default (custom-if-present-else-default — AC-005).
        for panel in self.editor_mounts.code_documents.panels() {
            panel.reload_keymap_from_settings(&settings);
        }

        use crate::settings_editor_section::RICH_ACTION_ID_PREFIX;
        let rich_overrides: Vec<(&str, &str)> = self.settings.state.current
            .editor_keybindings
            .iter()
            .filter_map(|binding| {
                binding
                    .action_id
                    .strip_prefix(RICH_ACTION_ID_PREFIX)
                    .map(|bare| (bare, binding.chord.as_str()))
            })
            .collect();
        let mut errors = Vec::new();
        for rich_state in self.editor_mounts.rich_documents.states() {
            match rich_state.lock() {
                Ok(mut state) => errors.extend(
                    state.reload_rich_keymap_from_overrides(rich_overrides.iter().copied()),
                ),
                Err(error) => errors.push(format!("rich keymap lock poisoned: {error}")),
            }
        }
        for error in errors {
            tracing::warn!(error = %error, "workspace rich-editor keybinding override ignored");
        }
    }

    /// Apply a wired [`crate::settings_dialog::SettingsOutcome`] against the live shell state (MT-018).
    /// Returns `true` if app state changed (so the caller repaints). A wired change mutates
    /// `workspace_settings` (and the in-memory theme/view_mode flags where they map) and schedules a
    /// debounced `PUT`; `Close` clears the open flag (flushing a pending save); `None` is a no-op.
    fn apply_settings_outcome(&mut self, outcome: crate::settings_dialog::SettingsOutcome) -> bool {
        use crate::settings_dialog::SettingsOutcome as O;
        let local_edit = matches!(
            &outcome,
            O::ThemeChanged(_) | O::ReduceMotionChanged(_)
                | O::ViewModeChanged(_) | O::CalendarTimezoneChanged(_)
                | O::KeybindingChanged { .. } | O::KeybindingReset { .. }
                | O::SwarmBoardDefaultOpenChanged(_) | O::SwarmModelSessionsMaxConcurrentChanged(_)
                | O::SwarmLaneDiagnosticsDefaultOpenChanged(_) | O::OperatorChatDefaultOpenChanged(_)
                | O::ResourceSamplingEnabledChanged(_)
                | O::SwarmMaxActionsPerFrameChanged(_)
                | O::SwarmLimitChanged { .. }
                | O::ResetLayout
                | O::EditorPrefsChanged(_) | O::SyntaxPaletteChanged(_)
                | O::EditorKeybindingChanged { .. } | O::EditorKeybindingReset { .. }
                | O::EditorPrefsReset | O::SyntaxPaletteReset
        );
        let changed = match outcome {
            O::None => false,
            O::SignInLifetimeChanged(choice) => {
                let Some(ctx) = self.settings_effect_context.as_ref() else { return false };
                if self.capturing_snapshot || model_is_acting(ctx) {
                    return false;
                }
                let dispatched = self.local_account.set_sign_in_lifetime(
                    choice, &self.rich_doc_base_url, self.runtime_handle.as_ref(), ctx,
                );
                use crate::diagnostics::gui_events::{GuiDiagnosticOperation, GuiDiagnosticPhase};
                crate::diagnostics::gui_events::record_gui_observation(
                    GuiDiagnosticOperation::SettingsOutcome,
                    if dispatched { GuiDiagnosticPhase::Accepted } else { GuiDiagnosticPhase::Rejected },
                );
                dispatched
            }
            O::EngineProfilesRefreshRequested => {
                self.request_engine_profile_refresh();
                true
            }
            O::EngineProfileMutationRequested { token, request } => {
                self.dispatch_engine_profile_request(token, Some(request));
                true
            }
            O::SwarmLimitChanged { key, value } => {
                self.settings.state.current.set_swarm_limit(key, value);
                self.settings.state.changed(Instant::now());
                true
            }
            O::SwarmModelSessionsMaxConcurrentChanged(value) => {
                let desired = value.max(1);
                self.settings.state.current.swarm_model_sessions_max_concurrent = Some(desired);
                self.settings.state.changed(Instant::now());
                self.request_swarm_concurrency(Some(desired));
                true
            }
            O::OpenModuleFeature(pane_type) => {
                let author = crate::settings_dialog::feature_open_author_id(&pane_type);
                let attributed = self.dispatched_target().as_deref() == Some(author.as_str());
                if attributed && !self.begin_open_surface(&author) {
                    self.engine_profiles.navigation_failed();
                } else if self.open_content_on_active_pane(pane_type, None) {
                    self.close_settings();
                } else {
                    self.engine_profiles.navigation_failed();
                }
                true
            }
            O::PopOut => self.detach_settings(),
            O::Redock => self.redock_settings(),
            O::CloudByokKeySaveRequested { provider } => {
                let accepted = self.dispatch_cloud_byok(&provider, true);
                if accepted {
                    self.ack_cloud_action(&crate::settings_dialog::cloud_byok_save_author_id(
                        &provider,
                    ));
                }
                true
            }
            O::CloudByokKeyRemoveRequested { provider } => {
                let accepted = self.dispatch_cloud_byok(&provider, false);
                if accepted {
                    self.ack_cloud_action(&crate::settings_dialog::cloud_byok_remove_author_id(
                        &provider,
                    ));
                }
                true
            }
            O::CliBridgeLoginRequested { provider } => {
                if self.launch_cli_bridge_login(&provider) {
                    self.ack_cloud_transition(
                        &crate::settings_dialog::cloud_cli_login_confirm_author_id(&provider),
                    );
                }
                true
            }
            O::CliBridgeLoginInputSubmitted { provider, input } => {
                if self.dispatch_cli_login(&provider, Some(input), false) {
                    self.ack_cloud_action(&crate::settings_dialog::cloud_cli_login_send_author_id(
                        &provider,
                    ));
                }
                true
            }
            O::CliBridgeLoginStopRequested { provider } => {
                if self.dispatch_cli_login(&provider, None, true) {
                    self.ack_cloud_action(&crate::settings_dialog::cloud_cli_login_stop_author_id(
                        &provider,
                    ));
                }
                true
            }
            O::CliBridgeLoginPanelClosed { provider } => {
                if self.cloud_models.login_panel().is_some_and(|p| {
                    p.provider == provider
                        && (p.state.is_terminal() || (p.session_id.is_empty() && p.error.is_some()))
                }) {
                    self.clear_cloud_edit_state();
                    self.cloud_models.close_login_panel();
                    self.cloud_panel_generation = self.cloud_panel_generation.wrapping_add(1);
                    self.ack_cloud_transition(
                        &crate::settings_dialog::cloud_cli_login_close_author_id(&provider),
                    );
                }
                true
            }
            O::Close => {
                self.close_settings();
                true
            }
            O::ReduceMotionChanged(reduce_motion) => {
                if self.settings.state.current.reduce_motion == reduce_motion {
                    return false;
                }
                self.settings.state.current.reduce_motion = reduce_motion;
                for ctx in [
                    self.frame_ctx.as_ref(),
                    self.settings_detached_context.as_ref(),
                    self.settings_effect_context.as_ref(),
                ].into_iter().flatten() {
                    motion_preference::apply_motion_preference(ctx, reduce_motion);
                    ctx.request_repaint();
                }
                self.settings.state.changed(Instant::now());
                true
            }
            O::ThemeChanged(theme) => {
                self.settings.state.current.theme = theme;
                // Back the in-memory MT-003 theme flag; apply at the START of next frame (red-team
                // R4/MC4) so no widget renders with mixed visuals this frame.
                self.pending_theme_change = Some(theme.into());
                self.settings.state.changed(Instant::now());
                true
            }
            O::ViewModeChanged(mode) => {
                self.settings.state.current.view_mode = mode;
                // Back the in-memory MT-015 view_mode flag.
                self.view_mode = match mode {
                    handshake_app_state_settings::model::SettingsViewMode::Nsfw => ViewMode::Nsfw,
                    handshake_app_state_settings::model::SettingsViewMode::Sfw => ViewMode::Sfw,
                };
                self.settings.state.changed(Instant::now());
                true
            }
            O::CalendarTimezoneChanged(tzid) => {
                if tzid.parse::<chrono_tz::Tz>().is_err()
                    || tzid == self.settings.state.current.calendar_view_tzid
                {
                    return false;
                }
                self.settings.state.current.calendar_view_tzid = tzid;
                self.sync_calendar_today();
                self.settings.state.changed(Instant::now());
                true
            }
            O::KeybindingChanged { action_id, chord } => {
                self.settings.state.current.set_chord(&action_id, chord);
                self.settings.state.changed(Instant::now());
                true
            }
            O::KeybindingReset { action_id } => {
                if let Some(action) = handshake_app_state_settings::model::APP_KEYBINDING_ACTIONS
                    .iter()
                    .find(|a| a.id == action_id)
                {
                    self.settings.state.current
                        .set_chord(&action_id, action.default_chord.to_owned());
                    self.settings.state.changed(Instant::now());
                    if !self.capturing_snapshot {
                        crate::diagnostics::gui_events::record_gui_observation(
                            crate::diagnostics::gui_events::GuiDiagnosticOperation::SettingsOutcome,
                            crate::diagnostics::gui_events::GuiDiagnosticPhase::Accepted,
                        );
                    }
                    return true;
                }
                false
            }
            O::SwarmBoardDefaultOpenChanged(value) => {
                self.settings.state.current.swarm_board_default_open = value;
                self.settings.state.changed(Instant::now());
                true
            }
            O::SwarmLaneDiagnosticsDefaultOpenChanged(value) => {
                self.settings.state.current.swarm_lane_diagnostics_default_open = value;
                self.settings.state.changed(Instant::now());
                true
            }
            O::OperatorChatDefaultOpenChanged(value) => {
                self.settings.state.current.operator_chat_default_open = value;
                self.settings.state.changed(Instant::now());
                true
            }
            O::SwarmMaxActionsPerFrameChanged(value) => {
                let limit = crate::mcp::clamp_admission_budget(value);
                self.settings.state.current.swarm_max_actions_per_frame = Some(limit);
                self.mcp_action_channel.lock().unwrap_or_else(|e| e.into_inner()).set_burst_limit(limit);
                self.settings.state.changed(Instant::now());
                true
            }
            O::ResourceSamplingEnabledChanged(value) => {
                self.settings.state.current.resource_sampling_enabled = value;
                self.settings.state.changed(Instant::now());
                true
            }
            O::ResetLayout => {
                // Same action as VIEW > Reset Layout: arm the confirmation (red-team MC7), do not wipe
                // here. A future confirmation overlay / agent path triggers `confirm_reset_layout`.
                self.arm_reset_layout();
                true
            }
            O::OpenModelSessionLaunch => {
                self.close_settings();
                self.open_model_launch();
                true
            }
            O::RetryPersistence => {
                self.settings.state.retry(Instant::now())
            }
            O::DismissPersistenceProblem => {
                self.settings.state.dismiss_problem();
                true
            }
            // MT-072 (FAIL_V2): editor settings are now authoritative on the canonical PreferenceRecord
            // surface (§10.17) — they no longer ride the opaque /settings document. Each control edit
            // optimistically updates the in-memory + live editor state, then enqueues a typed PUT to the
            // stable `view-defaults.editor.*` preference id(s) that changed. A validation / unavailable
            // failure surfaces on the dialog status row when the write's delivery is drained.
            O::EditorPrefsChanged(prefs) => {
                let prev = self.settings.state.current.editor_prefs;
                self.settings.state.current.editor_prefs = prefs;
                // WIRE-INTO-LIVE (MT-072 note 87): push the new prefs into the running MT-079 code panel
                // so the edit takes effect this frame, not only on the persisted record.
                self.sync_editor_prefs_to_panel();
                self.settings.state.write_editor_prefs(&prev);
                true
            }
            O::SyntaxPaletteChanged(palette) => {
                let prev = self.settings.state.current.syntax_palette.clone();
                self.settings.state.current.syntax_palette = palette.clone();
                // WIRE-INTO-LIVE (wave-6 S6 item 3): a Custom swatch edit, and a Custom -> Standard/Muted
                // switch, must repaint/clear the mounted code panel immediately, not only after an
                // unrelated prefs sync or settings reload.
                for panel in self.editor_mounts.code_documents.panels() {
                    panel.set_syntax_palette(self.settings.state.current.syntax_palette.clone());
                }
                self.settings.state.write_syntax_palette(&prev);
                true
            }
            O::EditorKeybindingChanged { action_id, chord } => {
                if let Err(message) =
                    crate::settings_editor_section::validate_editor_keybinding_change(
                        &self.settings.state.current,
                        &action_id,
                        &chord,
                    )
                {
                    self.settings.state.refuse(message);
                    if !self.capturing_snapshot {
                        crate::diagnostics::gui_events::record_gui_observation(
                            crate::diagnostics::gui_events::GuiDiagnosticOperation::SettingsOutcome,
                            crate::diagnostics::gui_events::GuiDiagnosticPhase::Rejected,
                        );
                    }
                    return true;
                }
                // The override map is persisted as the single canonical
                // `view-defaults.editor.keybinding-overrides` json-object preference (action_id -> chord).
                self.settings.state.current.set_editor_chord(&action_id, chord);
                // WIRE-INTO-LIVE (AC-005 live side): rebind both mounted editor keymaps so code and
                // rich-editor chord overrides take effect immediately, not only in the Settings table.
                self.sync_editor_keymap_to_panel();
                self.write_editor_keybindings();
                true
            }
            O::EditorKeybindingReset { action_id } => {
                if self.settings.state.current.clear_editor_chord(&action_id) {
                    // Re-sync so the cleared action reverts to its default on the live editor too.
                    self.sync_editor_keymap_to_panel();
                    self.write_editor_keybindings();
                    if !self.capturing_snapshot {
                        crate::diagnostics::gui_events::record_gui_observation(
                            crate::diagnostics::gui_events::GuiDiagnosticOperation::SettingsOutcome,
                            crate::diagnostics::gui_events::GuiDiagnosticPhase::Accepted,
                        );
                    }
                    return true;
                }
                false
            }
            O::EditorPrefsReset => {
                // SET-UI-002: reset every editor scalar preference to its registry default via the
                // canonical `.../reset` route (a revision-bumping mutation with a receipt, not a delete).
                // Optimistically restore local defaults + the live editors; the hydrate that follows the
                // resets reconciles against canonical state.
                self.settings.state.current.editor_prefs =
                    handshake_app_state_settings::model::EditorPrefs::default();
                self.sync_editor_prefs_to_panel();
                for preference_id in [
                    handshake_app_state_settings::preferences::PREF_EDITOR_FONT_SIZE,
                    handshake_app_state_settings::preferences::PREF_EDITOR_TAB_SIZE,
                    handshake_app_state_settings::preferences::PREF_EDITOR_INSERT_SPACES,
                    handshake_app_state_settings::preferences::PREF_EDITOR_WORD_WRAP,
                    handshake_app_state_settings::preferences::PREF_EDITOR_WORD_WRAP_COLUMN,
                    handshake_app_state_settings::preferences::PREF_EDITOR_RENDER_WHITESPACE,
                    handshake_app_state_settings::preferences::PREF_EDITOR_MINIMAP_ENABLED,
                    handshake_app_state_settings::preferences::PREF_EDITOR_STICKY_SCROLL,
                    handshake_app_state_settings::preferences::PREF_EDITOR_LINE_NUMBERS,
                    handshake_app_state_settings::preferences::PREF_EDITOR_LINE_HEIGHT,
                    handshake_app_state_settings::preferences::PREF_EDITOR_BRACKET_MATCHING,
                    handshake_app_state_settings::preferences::PREF_EDITOR_INDENT_GUIDES,
                    handshake_app_state_settings::preferences::PREF_EDITOR_READING_MODE_DEFAULT,
                ] {
                    self.settings.state.write(
                        handshake_app_state_settings::preferences::PreferenceWriteKind::Reset {
                            preference_id: preference_id.to_owned(),
                        },
                    );
                }
                true
            }
            O::SyntaxPaletteReset => {
                self.settings.state.current.syntax_palette =
                    handshake_app_state_settings::model::SyntaxPalette::default();
                for panel in self.editor_mounts.code_documents.panels() {
                    panel.set_syntax_palette(self.settings.state.current.syntax_palette.clone());
                }
                for preference_id in [
                    handshake_app_state_settings::preferences::PREF_EDITOR_SYNTAX_PALETTE_MODE,
                    handshake_app_state_settings::preferences::PREF_EDITOR_SYNTAX_CUSTOM_COLORS,
                ] {
                    self.settings.state.write(
                        handshake_app_state_settings::preferences::PreferenceWriteKind::Reset {
                            preference_id: preference_id.to_owned(),
                        },
                    );
                }
                true
            }
            O::WorksurfaceInspectorDumpRequested => {
                match self.queue_worksurface_snapshot() {
                    Ok(_) => true,
                    Err(err) => {
                        self.worksurface_inspector_last_dump =
                            Some(format!("Worksurface snapshot failed: {err}"));
                        true
                    }
                }
            }
        };
        if changed && local_edit && !self.capturing_snapshot {
            crate::diagnostics::gui_events::record_gui_observation(
                crate::diagnostics::gui_events::GuiDiagnosticOperation::SettingsOutcome,
                crate::diagnostics::gui_events::GuiDiagnosticPhase::Accepted,
            );
        }
        changed
    }

    /// Drive settings persistence every frame and render the dialog only while it is open. Persistence
    /// must remain live after close: if close flushes while a GET/PUT owns the I/O slot, the deferred
    /// save is re-armed and this driver dispatches it as soon as that operation completes.
    fn drive_settings_dialog(&mut self, ctx: &egui::Context) {
        if !self.capturing_snapshot {
            self.pump_cloud_access(ctx);
        }
        self.drive_settings_saving(ctx);
        if !self.capturing_snapshot {
            self.pump_swarm_concurrency(ctx);
        }
        if !self.settings_open {
            return;
        }
        // MT-087: build the live internal_diagnostics projection + the active palette the Settings ->
        // Diagnostics section renders from. Built into locals first (owned values) so the borrows do not
        // conflict with the `&self.settings.state.current` borrow the SettingsView also takes.
        if self.settings_detached {
            self.drive_settings_detached_window(ctx);
        } else {
            self.render_settings_surface(ctx, false);
        }
    }

    /// The settings line of the status bar, where it covers nothing. The open Settings window has its own.
    fn settings_problem_segment(&mut self, ui: &mut egui::Ui) {
        // Without a server the bar says so already.
        if self.settings_open || (self.backend_is_down() && self.settings.state.problem().is_retried()) {
            return;
        }
        let Some(line) = self.settings.state.problem().line() else {
            return;
        };
        let chosen = crate::settings_dialog::persistence_problem_row(
            ui,
            &line,
            self.settings.state.problem().operation(),
        );
        if let Some(chosen) = chosen {
            self.apply_settings_outcome(chosen);
        }
    }

    fn action_limit(&self) -> usize {
        self.settings.state.current.swarm_max_actions_per_frame.unwrap_or(crate::mcp::MAX_ACTIONS_PER_BURST)
    }

    fn drive_settings_detached_window(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        let window_id =
            crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY);
        let viewport_id =
            egui::ViewportId::from_hash_of(crate::settings_dialog::SETTINGS_POPOUT_KEY);
        let windows = self
            .mcp_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if self.settings_detached_exit_pending.is_some() && windows.is_close_ready(&window_id) {
            if let Some(exit) = self.settings_detached_exit_pending.take() {
                self.apply_settings_outcome(exit);
            }
            ctx.request_repaint();
            return;
        }
        let title =
            crate::popout_window::popout_title_for(crate::settings_dialog::SETTINGS_WINDOW_LABEL);
        let epoch = match windows.register(crate::mcp::ArgusWindowDescriptor {
            window_id: window_id.clone(), viewport_id, title: title.clone(),
        }) { Ok(epoch) => epoch, Err(_) => return };
        ctx.show_viewport_immediate(
            viewport_id,
            egui::ViewportBuilder::default()
                .with_title(title.clone())
                .with_inner_size([560.0, 700.0])
                .with_active(false),
            |ctx, class| {
                let closing = ctx.input(|i| i.viewport().close_requested());
                let admit = !closing && self.settings_detached_exit_pending.is_none();
                set_window_action_limit(&windows, &window_id, self.action_limit());
                let own_events = ctx.input(|input| input.events.len());
                if windows
                    .pump_viewport_input(ctx, &window_id, admit)
                    .unwrap_or(false)
                {
                    ctx.request_repaint();
                }
                // What the pump added here is a model's, as in the popped-out panes.
                let model = ctx.input(|input| input.events.len()) > own_events;
                let main_window = code_explorer_view::by_model(ctx);
                let inherited = class == egui::ViewportClass::Embedded && main_window;
                code_explorer_view::note_model_acting(ctx, model || inherited);
                self.render_settings_surface(ctx, true);
                code_explorer_view::note_model_acting(ctx, main_window);
                let outer_rect_px = ctx.input(|input| input.viewport().outer_rect).map(|rect| {
                    let scale = ctx.pixels_per_point();
                    (
                        (rect.min.x * scale).round() as i32,
                        (rect.min.y * scale).round() as i32,
                        (rect.max.x * scale).round() as i32,
                        (rect.max.y * scale).round() as i32,
                    )
                });
                crate::mcp::screenshot::record_viewport_window_handle(&windows, &window_id, epoch, ctx, &title, outer_rect_px);
                if closing && self.settings_detached_exit_pending.is_none() {
                    crate::settings_dialog::clear_cloud_key_state(ctx,&mut self.cloud_models);
                    self.engine_profiles.exit();self.engine_profiles_response=None;

                    self.clear_cloud_edit_state();
                    self.settings_detached_exit_pending =
                        Some(crate::settings_dialog::SettingsOutcome::Close);
                    windows.begin_close(&window_id);
                    ctx.request_repaint();
                }
            },
        );
    }


    fn dispatch_engine_profile_request(
        &mut self,
        token: crate::settings_dialog::EngineProfileUiToken,
        request: Option<crate::backend_client::EngineProfileMutationRequestV1>,
    ) {
        use crate::diagnostics::gui_events::{record_gui_observation, GuiDiagnosticOperation as GuiOp, GuiDiagnosticPhase as GuiPhase};
        let mutation = request.is_some();
        let operation = if mutation { GuiOp::EngineProfileMutation } else { GuiOp::EngineProfileRefresh };
        let Some(account) = self.local_account.context().cloned()
            .filter(|account| account.is_active())
        else {
            if !self.capturing_snapshot { record_gui_observation(operation, GuiPhase::Rejected); }
            self.engine_profiles.complete(&token, Err("Account login required".to_owned()));
            return;
        };
        let scope = &token.scope;
        if scope.workspace_id != self.active_project_id
            || scope.account_id != account.account_id
            || scope.principal_id != account.principal_id
            || scope.session_id != account.session_id
            || scope.access_space_id != account.access_space_id
        {
            if !self.capturing_snapshot { record_gui_observation(operation, GuiPhase::Rejected); }
            self.engine_profiles.complete(&token, Err("Account context changed".to_owned()));
            return;
        }
        let Some(handle) = self.runtime_handle.clone() else {
            if !self.capturing_snapshot { record_gui_observation(operation, GuiPhase::Unavailable); }
            self.engine_profiles.complete(&token, Err("Backend unavailable".to_owned()));
            return;
        };
        let client = crate::backend_client::ModelRuntimeRegistryClient::new(
            &self.rich_doc_base_url, handle,
        ).with_authenticated_context(Some(account.clone()));
        let cell: crate::backend_client::EngineProfileRegistryCell =
            Arc::new(Mutex::new(None));
        if let Some(request) = request {
            client.mutate_engine_profiles(&self.active_project_id, &request, cell.clone());
        } else {
            client.fetch_engine_profiles(&self.active_project_id, cell.clone());
        }
        self.engine_profiles_response = Some(PendingEngineProfileResponse {
            token, workspace_id: self.active_project_id.clone(), account, cell, mutation,
        });
        if !self.capturing_snapshot { record_gui_observation(operation, GuiPhase::Pending); }
    }

    /// MT-196: what the Engine Profiles page asks about the model folder.
    fn send_model_folder_request(&mut self) {
        let Some(account) = self.local_account.context().cloned().filter(|account| account.is_active()) else { return; };
        let Some(handle) = self.runtime_handle.clone() else { return; };
        let Some((call, cell)) = self.engine_profiles.poll_model_folder() else { return; };
        crate::backend_client::ModelRuntimeRegistryClient::new(&self.rich_doc_base_url, handle)
            .with_authenticated_context(Some(account))
            .model_folder(call, cell);
    }

    fn request_engine_profile_refresh(&mut self) {
        if let Some(token) = self.engine_profiles.begin_refresh() {
            self.dispatch_engine_profile_request(token, None);
        }
    }

    fn pump_engine_profile_response(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.engine_profiles_response.as_ref() else { return; };
        let current = pending.workspace_id == self.active_project_id
            && pending.token.open_count == self.settings_open_count
            && pending.account.is_active()
            && self.local_account.context()
                .is_some_and(|account| Arc::ptr_eq(account, &pending.account));
        if !current {
            if !self.capturing_snapshot {
                crate::diagnostics::gui_events::record_gui_observation(
                    crate::diagnostics::gui_events::GuiDiagnosticOperation::SettingsOutcome,
                    crate::diagnostics::gui_events::GuiDiagnosticPhase::Stale,
                );
            }
            self.engine_profiles_response = None;
            self.engine_profiles.exit();
            return;
        }
        let delivered = pending.cell.try_lock().ok().and_then(|mut cell| cell.take());
        if let Some(result) = delivered {
            if let Some(pending) = self.engine_profiles_response.take() {
                let applied = self.engine_profiles.complete(&pending.token, result);
                if applied && pending.mutation && !self.capturing_snapshot {
                    if let Some(refresh) = &self.operator_chat_inventory_refresh {
                        refresh.refresh(&pending.workspace_id, &pending.account);
                    }
                }
            }
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    fn render_settings_surface(&mut self, ctx: &egui::Context, detached: bool) {
        motion_preference::apply_motion_preference(ctx, self.settings.state.current.reduce_motion);
        if detached && !self.capturing_snapshot {
            self.settings_detached_context=Some(ctx.clone());
            if self.kumihimo_host.is_none() {self.prepare_kumihimo(ctx);}
        }
        if !self.capturing_snapshot {
            let scope = self.local_account.context()
                .filter(|account| account.is_active())
                .map(|account| crate::settings_dialog::EngineProfilesScope {
                    account_id: account.account_id.clone(),
                    principal_id: account.principal_id.clone(),
                    session_id: account.session_id.clone(),
                    access_space_id: account.access_space_id.clone(),
                    workspace_id: self.active_project_id.clone(),
                });
            self.engine_profiles.bind_scope(scope);
            self.engine_profiles.begin_open(self.settings_open_count);
            self.pump_engine_profile_response(ctx);
            if self.engine_profiles.needs_registry_refresh() {
                self.request_engine_profile_refresh();
            }
            self.send_model_folder_request();
        }
        let was_general_tab = self.engine_profiles.is_general_tab();
        let diagnostics_view = self.diagnostics_view();
        if self.backend_is_down() {
            self.settings_diagnostics_force_open = true;
        }
        let diagnostics_force_open = self.settings_diagnostics_force_open;
        let problem_line = self.settings.state.problem().line();
        let palette = self.current_theme.palette();
        let kumihimo_owner=self.kumihimo_host.clone();
        let mut cloud_projection = if self.capturing_snapshot {
            self.cloud_models.snapshot_projection()
        } else {
            crate::settings_dialog::CloudModelsSettingsState::default()
        };
        let cloud = if self.capturing_snapshot {
            &mut cloud_projection
        } else {
            &mut self.cloud_models
        };
        let mut profiles_projection = self.engine_profiles.snapshot_projection();
        let engine_profiles = if self.capturing_snapshot {
            &mut profiles_projection
        } else {
            &mut self.engine_profiles
        };
        let mut registered_features: Vec<_> = self.factories.keys()
            .filter(|feature| !matches!(feature, PaneType::Placeholder(label) if label.is_empty()))
            .cloned().collect();
        registered_features.sort_by_key(|feature| feature.label());
        let view = crate::settings_dialog::SettingsView {
            engine_profiles,
            sign_in: self.local_account.sign_in.settings(),
            registered_features: &registered_features,
            open_count: self.settings_open_count,
            swarm_model_sessions: &self.swarm_model_sessions,
            cloud,
            settings: &self.settings.state.current,
            persist_error: problem_line.as_deref(),
            persist_retry_operation: self.settings.state.problem().operation()
                .filter(|_| problem_line.is_some()),
            diagnostics: &diagnostics_view,
            diagnostics_force_open,
            palette: &palette,
            worksurface_inspector_last_dump: self.worksurface_inspector_last_dump.as_deref(),
            preference_provenance: self.settings.state.provenance(),
        };
        if self.capturing_snapshot && !self.settings_snapshot_query.is_empty() {
            crate::settings_dialog::prime_query(
                ctx,
                self.settings_open_count,
                self.settings_snapshot_query.clone(),
            );
        }
        let frame = if detached {
            let Some(owner)=kumihimo_owner else {tracing::error!("Settings Kumihimo owner is unavailable");return;};
            let mut view=Some(view);
            let mut frame=None;
            egui::CentralPanel::default().show(ctx,|ui| {
                let result=owner.lock().unwrap_or_else(|error|error.into_inner()).render_settings(ui,&palette,|ui| {
                    if let Some(view)=view.take() {frame=Some(crate::settings_dialog::show_in_ui(ui,view,true));}
                });
                if let Err(error)=result {tracing::error!(%error,"Settings Kumihimo content mount failed");ui.label("Settings layout is unavailable. Resize or close this window.");}
            });
            let Some(frame)=frame else {return;};frame
        } else {
            crate::settings_dialog::show(ctx, view)
        };
        if !self.capturing_snapshot {
            if was_general_tab != self.engine_profiles.is_general_tab() {
                crate::diagnostics::gui_events::record_gui_observation(
                    crate::diagnostics::gui_events::GuiDiagnosticOperation::SettingsTab,
                    crate::diagnostics::gui_events::GuiDiagnosticPhase::Accepted,
                );
            }
            self.settings_snapshot_query = frame.query;
            for token in frame.orphaned_engine_profile_operations {
                if self.engine_profiles_response.as_ref()
                    .is_some_and(|pending| pending.token == token)
                {
                    self.engine_profiles_response = None;
                }
            }
        }
        if detached && self.settings_detached_exit_pending.is_some() {
            ctx.request_repaint();
            return;
        }
        self.settings_effect_context = Some(ctx.clone());
        let exit = detached
            && matches!(
                frame.outcome,
                crate::settings_dialog::SettingsOutcome::Close
                    | crate::settings_dialog::SettingsOutcome::Redock
            );
        if exit {
            self.clear_cloud_edit_state();
            let author = if frame.outcome == crate::settings_dialog::SettingsOutcome::Close {
                crate::settings_dialog::CLOSE_AUTHOR_ID
            } else {
                crate::settings_dialog::SETTINGS_REDOCK_AUTHOR_ID
            };
            self.ack_cloud_action(author);
            self.settings_detached_exit_pending = Some(frame.outcome);
            self.mcp_windows
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .begin_close(&crate::popout_window::argus_window_id(
                    crate::settings_dialog::SETTINGS_POPOUT_KEY,
                ));
            ctx.request_repaint();
        } else {
            let closes = frame.outcome == crate::settings_dialog::SettingsOutcome::Close;
            if self.apply_settings_outcome(frame.outcome) {
                // The docked Settings is gone with this click, and its Close control with it.
                if closes {
                    crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                        ctx, crate::settings_dialog::CLOSE_AUTHOR_ID);
                }
                ctx.request_repaint();
            }
        }
        self.settings_effect_context = None;
    }

    /// Whether the About box is requested open (MT-015 HELP menu).
    pub fn about_open(&self) -> bool {
        self.about_open
    }

    /// Whether a Reset-Layout confirmation is currently armed (MT-015 VIEW menu; red-team MC7/R7). The
    /// reset does not happen until [`confirm_reset_layout`](Self::confirm_reset_layout) is called.
    pub fn reset_layout_pending(&self) -> bool {
        self.reset_layout_pending.is_some()
    }

    /// Retain the workspace and account that requested the confirmation.
    fn arm_reset_layout(&mut self) {
        self.reset_layout_pending = Some(ResetLayoutRequest {
            workspace_id: self.active_project_id.clone(),
            account: self.local_account.context().cloned(),
            phase: ResetLayoutPhase::Confirm, focus_cancel: true, error: None,
        });
    }

    fn reset_layout_request_is_current(&self) -> bool {
        self.reset_layout_pending.as_ref().is_some_and(|request| {
            request.workspace_id == self.active_project_id && match (&request.account, self.local_account.context()) {
                (Some(previous), Some(current)) => Arc::ptr_eq(previous, current) && current.is_active(),
                (None, None) => true,
                _ => false,
            }
        })
    }

    /// Apply an explicit confirmation only after the original context and pop-out drain are current.
    pub fn confirm_reset_layout(&mut self) -> bool {
        if !self.reset_layout_request_is_current() {
            self.cancel_reset_layout();
            return false;
        }
        let popouts = self.popout_manager.popped_out_ids();
        if !popouts.is_empty() {
            for pane in popouts { self.popout_manager.merge_back(&pane); }
            self.reset_layout_pending.as_mut().unwrap().phase = ResetLayoutPhase::ClosingPopouts;
            return false;
        }
        let panes: Vec<PaneId> = default_panes().into_iter().map(|pane| pane.pane_id).collect();
        if let Some(owner) = &self.kumihimo_host {
            let result = owner.lock().unwrap_or_else(|error| error.into_inner())
                .reset_root_layout(&panes, SplitWeights::WORK_SURFACE_START);
            if let Err(error) = result {
                let request = self.reset_layout_pending.as_mut().unwrap();
                request.phase = ResetLayoutPhase::Confirm;
                request.focus_cancel = true;
                request.error = Some(format!("Layout reset failed: {error}"));
                return false;
            }
        }
        self.reset_layout_pending = None;
        let project = self.active_project_id.clone();
        self.reset_to_default_layout(&project);
        self.layout_restore.forget_unread_files();
        self.layout.state.replace_stored(Instant::now());
        true
    }

    pub fn cancel_reset_layout(&mut self) {
        self.reset_layout_pending = None;
    }

    fn drive_reset_layout_dialog(&mut self, ctx: &egui::Context) {
        if self.reset_layout_pending.is_none() { return; }
        let live = !self.capturing_snapshot;
        if live && !self.reset_layout_request_is_current() {
            self.cancel_reset_layout();
            return;
        }
        if live && self.reset_layout_pending.as_ref().is_some_and(|request| matches!(request.phase, ResetLayoutPhase::ClosingPopouts))
            && self.popout_manager.is_empty() {
            self.confirm_reset_layout();
            if self.reset_layout_pending.is_none() { return; }
        }
        let request = self.reset_layout_pending.as_mut().unwrap();
        let closing = matches!(request.phase, ResetLayoutPhase::ClosingPopouts);
        let focus_cancel = live && std::mem::take(&mut request.focus_cancel);
        let mut confirm = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("layout-reset-dialog")).show(ctx, |ui| {
            ui.ctx().accesskit_node_builder(ui.id(), |node| {
                node.set_role(egui::accesskit::Role::Dialog);
                node.set_author_id("layout.reset.dialog");
                node.set_label("Reset Layout");
            });
            ui.heading("Reset Layout");
            if closing {
                ui.label("Closing detached panes before restoring the default layout...");
                if live { ui.spinner(); }
                return;
            }
            ui.label("Restore the default pane arrangement and tabs for this workspace?");
            ui.label("Save your work before resetting. Detached panes close after confirmation.");
            if let Some(error) = &request.error { ui.colored_label(ui.visuals().error_fg_color, error); }
            ui.horizontal(|ui| {
                let response = ui.button("Cancel");
                ui.ctx().accesskit_node_builder(response.id, |node| node.set_author_id("layout.reset.cancel"));
                if focus_cancel { response.request_focus(); }
                cancel = response.clicked();
                let response = ui.button("Reset layout");
                ui.ctx().accesskit_node_builder(response.id, |node| node.set_author_id("layout.reset.confirm"));
                confirm = response.clicked();
            });
        });
        if live {
            if !closing && (cancel || modal.should_close()) { self.cancel_reset_layout(); }
            else if !closing && confirm { self.confirm_reset_layout(); }
            if closing { ctx.request_repaint_after(std::time::Duration::from_millis(50)); }
        }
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

    /// Close the active tab on the active (or fallback) pane (MT-015 FILE > Close Tab). Returns `true`
    /// if a tab was removed. Pinned tabs are protected by [`TabBarState::close_tab`] (no-op). With no
    /// active pane, the deterministic fallback target ([`module_target_pane`](Self::module_target_pane))
    /// is used so the menu item still acts on a sensible pane.
    fn close_active_tab(&mut self) -> bool {
        let Some(target) = self.module_target_pane() else {
            return false;
        };
        let index = self
            .tab_bar_states
            .get(&target)
            .and_then(|bar| bar.active().map(|_| bar.active_index));
        index.is_some_and(|index| self.request_tab_close(target, index))
    }

    fn request_tab_close(&mut self, pane_id: PaneId, index: usize) -> bool {
        let Some(tab) = self
            .tab_bar_states
            .get(&pane_id)
            .and_then(|bar| bar.tabs.get(index))
            .cloned()
        else {
            return false;
        };
        if tab.pinned {
            return false;
        }
        if matches!(tab.pane_type, PaneType::CodeSymbol) && tab.dirty {
            let Some(document_key) = self.code_document_key_for_tab(&tab) else {
                return false;
            };
            self.pending_dirty_code_tab_close = Some(document_key);
            self.quick_switcher_nav_status = Some(format!(
                "Unsaved changes in {}: Save, Discard, or Cancel before closing",
                tab.label()
            ));
            return false;
        }
        if self.keep_new_note_open(&pane_id, &tab) {
            return false;
        }
        self.close_tab_now(pane_id, index)
    }

    fn find_pending_tab_close_target(
        &self,
        target: &PendingTabCloseTarget,
    ) -> Option<(PaneId, usize)> {
        let matches_target = |tab: &TabState| {
            tab.pane_type == target.pane_type && tab.content_id == target.content_id
        };
        if let Some(index) = self
            .tab_bar_states
            .get(&target.pane_id)
            .and_then(|bar| bar.tabs.iter().position(matches_target))
        {
            return Some((target.pane_id.clone(), index));
        }
        let mut pane_ids: Vec<PaneId> = self.tab_bar_states.keys().cloned().collect();
        pane_ids.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
        pane_ids.into_iter().find_map(|pane_id| {
            self.tab_bar_states
                .get(&pane_id)
                .and_then(|bar| bar.tabs.iter().position(matches_target))
                .map(|index| (pane_id, index))
        })
    }

    fn resume_pending_tab_close_batch(&mut self) {
        while let Some(target) = self.pending_tab_close_batch.pop_front() {
            let Some((pane_id, index)) = self.find_pending_tab_close_target(&target) else {
                continue;
            };
            let _ = self.request_tab_close(pane_id, index);
            if self.pending_dirty_code_tab_close.is_some() || self.new_notes.holds_a_close() {
                break;
            }
        }
    }

    fn code_document_key_for_tab(&self, tab: &TabState) -> Option<String> {
        if !matches!(tab.pane_type, PaneType::CodeSymbol) {
            return None;
        }
        let content_id = tab.content_id.as_deref().unwrap_or_default();
        if self.editor_mounts.code_documents.contains(content_id) {
            return Some(content_id.to_owned());
        }
        let panel = self
            .editor_mounts
            .code_documents
            .panel_for_content_id((!content_id.is_empty()).then_some(content_id));
        let path = panel.file_path();
        if path.trim().is_empty() {
            None
        } else {
            Some(code_path::key(std::path::Path::new(&path)))
        }
    }

    fn find_code_tab_by_document_key(&self, document_key: &str) -> Option<(PaneId, usize)> {
        let mut pane_ids: Vec<PaneId> = self.tab_bar_states.keys().cloned().collect();
        pane_ids.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
        pane_ids.into_iter().find_map(|pane_id| {
            self.tab_bar_states.get(&pane_id).and_then(|bar| {
                bar.tabs.iter().enumerate().find_map(|(index, tab)| {
                    (self.code_document_key_for_tab(tab).as_deref() == Some(document_key))
                        .then(|| (pane_id.clone(), index))
                })
            })
        })
    }

    fn close_tab_now(&mut self, pane_id: PaneId, index: usize) -> bool {
        let bar = self.tab_bar_states.get(&pane_id);
        let tab = bar.and_then(|bar| bar.tabs.get(index)).cloned();
        let closes_active_diagnostics = bar.is_some_and(|bar| {
            bar.active_index == index && tab.as_ref()
                .is_some_and(|tab| tab.pane_type == PaneType::SwarmLaneDiagnostics)
        });
        let closed = self
            .tab_bar_states
            .get_mut(&pane_id)
            .is_some_and(|bar| bar.close_tab(index));
        if !closed {
            return false;
        }
        if closes_active_diagnostics {
            self.retain_lane_diagnostics_state(&|mounted| mounted != &pane_id);
        }
        let Some(tab) = tab else { return true };
        if matches!(tab.pane_type, PaneType::LoomWikiPage) {
            if let Some(document_id) = tab.content_id.as_deref().filter(|id| !id.is_empty()) {
                let remaining_panes = self.retained_rich_document_views(document_id);
                if let Some(closed) = self.editor_mounts.rich_documents.retire_closed_view(
                    document_id,
                    pane_id.as_ref(),
                    &remaining_panes,
                ) {
                    self.forget_undo_document(&closed);
                }
                if !remaining_panes.iter().any(|id| id == pane_id.as_ref()) {
                    let view = (pane_id.as_ref().to_owned(), document_id.to_owned());
                    let _ = self.note_loads.update(self.frame_counter, NoteEvent::Retire(&view));
                }
            }
        }
        let Some(document_key) = self.code_document_key_for_tab(&tab) else {
            return true;
        };
        let still_open = self.tab_bar_states.values().any(|bar| {
            bar.tabs.iter().any(|candidate| {
                self.code_document_key_for_tab(candidate).as_deref() == Some(document_key.as_str())
            })
        });
        if !still_open {
            let content_id = tab.content_id.unwrap_or_default();
            let panel = if content_id.is_empty() {
                let panel = self.editor_mounts.code_documents.base_panel();
                panel.uninstall_editor_action_registry();
                Some(panel)
            } else {
                self.editor_mounts
                    .code_documents
                    .remove_document(&content_id)
            };
            if let Some(panel) = panel {
                // The code pane without a file keeps its text, and with it its history.
                if !content_id.is_empty() {
                    self.forget_undo_document(&panel.undo_key());
                }
                if let (Some(uri), Some(runtime)) =
                    (panel.format_uri(), self.runtime_handle.clone())
                {
                    let client = panel.lsp_client();
                    runtime.spawn(async move {
                        client.close_document(&uri).await;
                    });
                }
            }
            self.lsp_doc_sync.remove(&content_id);
            self.code_saves.note_blocks.bound.remove(&content_id);
            self.code_saves.note_blocks.saving.remove(&content_id);
            // A save that was still waiting goes with the tab: the person gave the text up.
            self.code_saves.state.forget(&document_key);
            self.close_code_document(&document_key);
            self.code_opening.sources.forget(&document_key);
        }
        true
    }

    /// Map a `NavigateToTab` payload (the React `PaneTabId` string) onto the native [`PaneType`] and
    /// open it on the active pane (MT-015 RUN/HELP menus). Returns `true` if the pane state changed.
    /// An unknown id is a safe no-op (returns `false`) rather than a panic.
    fn navigate_to_tab(&mut self, tab_id: &str) -> bool {
        let pane_type = match tab_id {
            "inference-lab" => PaneType::InferenceLab,
            "flight-recorder" => PaneType::FlightRecorder,
            "user-manual" => PaneType::UserManual,
            "swarm" => PaneType::Swarm,
            "swarm-lane-diagnostics" => PaneType::SwarmLaneDiagnostics,
            "operator-chat" => PaneType::OperatorChatLaunch,
            "wp1-orchestration-console" => PaneType::Wp1OrchestrationConsole,
            _ => return false,
        };
        self.open_content_on_active_pane(pane_type, None)
    }

    /// Resolve the active workspace's explicitly bound canonical filesystem root.
    ///
    /// This is the single definition consumed by both terminal cwd and model-folder seeding. It never
    /// consults the Handshake process cwd: an unbound/stale root is a typed launch blocker.
    fn active_workspace_root_text(&self) -> Result<String, WorkspaceRootError> {
        self.workspaces.list
            .workspace_root_text(&self.active_project_id)
    }

    /// Dispatch a [`MenuBarAction`] returned by the top menu bar into the shell's existing state-
    /// mutation paths (MT-015). Returns `true` if app state changed (so the caller can request a
    /// repaint + let the layout change-detector schedule a save). EXHAUSTIVE on `MenuBarAction` so a
    /// new menu action cannot be added without the shell handling it (compiler-enforced).
    ///
    /// `ctx` is needed for the genuine window action (Quit -> viewport Close). Disabled-leaf variants
    /// (document/editor/file-drawer/terminal targets that do not exist yet) are matched but are
    /// unreachable in MT-015 because their leaves render disabled; they are handled as explicit no-ops
    /// so the exhaustive match is honest about which surfaces are not yet wired.
    fn dispatch_menu_action(&mut self, ctx: &egui::Context, action: MenuBarAction) -> bool {
        match action {
            // ── Wired (target exists) ──────────────────────────────────────────────────────────────
            MenuBarAction::ToggleTheme => {
                self.current_theme = self.current_theme.toggled();
                self.apply_settings_outcome(crate::settings_dialog::SettingsOutcome::ThemeChanged(
                    handshake_app_state_settings::model::WorkspaceTheme::from(self.current_theme),
                ));
                // Apply the new palette THIS frame so the menu's checkmark + the shell flip together
                // with no one-frame flicker (red-team R4).
                self.apply_theme_if_changed(ctx);
                true
            }
            MenuBarAction::ToggleViewMode => {
                self.view_mode = self.view_mode.toggled();
                true
            }
            MenuBarAction::ToggleProjectDrawer => {
                self.left_rail_open = !self.left_rail_open;
                true
            }
            MenuBarAction::ToggleBottomPanel => {
                self.bottom_drawer_open = !self.bottom_drawer_open;
                true
            }
            MenuBarAction::ResetLayout => {
                // Arm the confirmation (red-team MC7/R7) — do NOT reset here. The actual reset requires
                // the rendered confirmation through `confirm_reset_layout`.
                self.arm_reset_layout();
                true
            }
            MenuBarAction::OpenQuickSwitcher => {
                // MT-017: route through the opener so the open generation bumps (overlay state reset).
                self.open_quick_switcher();
                true
            }
            MenuBarAction::OpenCommandPalette => {
                // MT-064 V5: both palette openers (OPERATOR and GO) are canonical Argus steps, so
                // the attribution follows the ACTUAL dispatched target instead of one hardcoded id.
                // A GO-menu palette open previously had no completion predicate at all.
                let dispatched = self.dispatched_target();
                let mt033_target = dispatched
                    .as_deref()
                    .filter(|target| {
                        matches!(
                            *target,
                            "menu.operator.command-palette" | "menu.go.command-palette"
                        )
                    })
                    .unwrap_or("menu.operator.command-palette")
                    .to_owned();
                let mt033_target = mt033_target.as_str();
                let mt033_attributed = dispatched.as_deref() == Some(mt033_target);
                if mt033_attributed {
                    let semantic = serde_json::json!({
                        "action": "open-command-palette",
                        "target": mt033_target,
                        "expected_dialog": crate::command_palette::PALETTE_DIALOG_AUTHOR_ID,
                    })
                    .to_string();
                    self.observed.stage_action
                        .begin(Instant::now(), mt033_target, semantic);
                }
                self.open_command_palette();
                if mt033_attributed {
                    self.observed.stage_action.applied_for(
                        mt033_target,
                        serde_json::json!({
                            "palette_open": self.command_palette_open,
                            "palette_open_generation": self.command_palette_open_count,
                            "dialog_author_id": crate::command_palette::PALETTE_DIALOG_AUTHOR_ID,
                        })
                        .to_string(),
                    );
                }
                true
            }
            MenuBarAction::OpenSettings => {
                self.open_settings();
                true
            }
            MenuBarAction::ShowAbout => {
                self.about_open = true;
                true
            }
            MenuBarAction::FocusNextPane => self.focus_pane(true),
            MenuBarAction::FocusPrevPane => self.focus_pane(false),
            MenuBarAction::CloseActiveTab => self.close_active_tab(),
            MenuBarAction::OpenSwarmBoard => self.navigate_to_tab("swarm"),
            MenuBarAction::NavigateToTab(tab_id) => {
                let attributed_target = (tab_id == "flight-recorder")
                    .then(|| self.dispatched_target())
                    .flatten()
                    .filter(|target| {
                        matches!(
                            target.as_str(),
                            "menu.operator.flight-recorder" | "menu.run.flight-recorder"
                        )
                    });
                let opened = self.navigate_to_tab(&tab_id);
                if opened {
                    if tab_id == "flight-recorder" {
                        // Operator/RUN menu parity with the palette route: every explicit open asks
                        // the existing one-active/one-queued driver for one current workspace read.
                        self.editor_mounts
                            .secondary
                            .fr_load_requested
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    if let (Some(target), Some(pane_id)) =
                        (attributed_target, self.active_pane.as_ref())
                    {
                        self.observed.flight_recorder_open
                            .begin(Instant::now(), &target, pane_id.to_string());
                    }
                }
                opened
            }
            MenuBarAction::OpenModelSessionLaunch => self.open_model_launch(),
            MenuBarAction::OpenTerminal => self.open_workspace_terminal(),
            MenuBarAction::OpenWorkspacePicker => self.open_workspace_root_dialog(),
            MenuBarAction::OpenCodeFile => {
                self.pick_code_file(ctx);
                true
            }
            MenuBarAction::OpenCodeFolder => {
                self.pick_code_folder(ctx);
                true
            }
            MenuBarAction::QuitApp => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                false
            }
            // WP-KERNEL-012 MT-069 (E11 menu wire-up): an editor FILE/EDIT menu item dispatches its real
            // editor command by id through the ONE shared dispatcher the command palette also calls
            // (`dispatch_editor_command`), so menu-driven and palette-driven editor actions share one path
            // (RISK-001). The menu handler routes by command id ONLY — no inline editor logic here.
            MenuBarAction::EditorCommand(command_id) => {
                self.dispatch_editor_command(ctx, command_id)
            }
            // WP-KERNEL-012 wave-6 (S6 item 1): a VIEW > Open Editor Surfaces entry OPENS its mounted
            // editor pane by routing the carried `view.*` open command through the ONE shared
            // `dispatch_palette_action` path the command palette also calls, so the menu open and the
            // palette open reach the SAME `open_content_on_active_pane` primitive (no forked open logic).
            MenuBarAction::OpenViewSurface(command_id) => {
                // WP-KERNEL-012 MT-079 V5: bind the canonical Argus click that is dispatching THIS
                // leaf to the durable host-mount observer BEFORE the open runs, so the pre-dispatch
                // tab facts are the ones the reconciler compares the post-state against. Attribution
                // is by the exact dispatched click target (the MT-036 discipline), so a pointer-driven
                // operator open never binds a receipt.
                let attributed = self
                    .dispatched_target()
                    .filter(|target| Self::view_surface_pane_type(target).is_some());
                if let Some(target) = attributed {
                    self.begin_open_surface(&target);
                }
                self.dispatch_palette_action(ctx, command_id)
            }
            MenuBarAction::FocusWindow(pane_id) => self.bring_pane_to_front(ctx, pane_id),
            MenuBarAction::AppCommand(command_id) => {
                let changed = self.dispatch_palette_action(ctx, command_id);
                for (author_id, _, command) in crate::top_menu_bar::AGENDA_MENU_ITEMS {
                    if *command == command_id {
                        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                            ctx, author_id,
                        );
                    }
                }
                changed
            }
            // ── Disabled in MT-015 (target surface is a future MT) — leaves render disabled, so these
            //    are unreachable; handled as explicit no-ops to keep the match honest + exhaustive. ──
            MenuBarAction::NewDocument
            | MenuBarAction::SaveActiveDocument
            | MenuBarAction::SaveAllDocuments
            | MenuBarAction::EditorUndo
            | MenuBarAction::EditorRedo
            | MenuBarAction::EditCut
            | MenuBarAction::EditCopy
            | MenuBarAction::EditPaste
            | MenuBarAction::OpenFindReplace
            | MenuBarAction::OpenWorkspaceSearch
            | MenuBarAction::ToggleFileDrawer => false,
        }
    }

    /// WP-KERNEL-012 MT-069: whether an editor pane is the focusable/active target this frame — the live
    /// ENABLE PREDICATE for the FILE/EDIT editor menu + palette items. True when the running pane registry
    /// holds at least one editor pane (`PaneType::CodeSymbol` code editor or `PaneType::LoomWikiPage`
    /// Notes/rich editor), which MT-079 host-mounts as the real editor factories. When no editor pane is
    /// mounted, the editor menu/palette items render DISABLED (honest, not fake-enabled). A poisoned/locked
    /// registry is treated as "no editor available" (fail-closed) rather than panicking on the frame.
    pub fn editor_available(&self) -> bool {
        if self.focused_handpick_note_binding().is_some() { return true }
        self.pane_registry
            .lock()
            .map(|reg| {
                reg.iter().any(|(_, record)| {
                    matches!(
                        record.pane_type,
                        PaneType::CodeSymbol | PaneType::LoomWikiPage
                    )
                })
            })
            .unwrap_or(false)
    }

    fn close_open_top_menu_after_leaf(&mut self, ctx: &egui::Context) {
        // A model leaf can dispatch while `refresh_mcp_snapshot` renders its isolated context. Close
        // the corresponding popup in the stored live frame as well; otherwise the next live frame
        // observes that stale popup and resurrects `mcp_open_top_menu`, leaving the newly opened
        // overlay disabled behind it.
        if self.capturing_snapshot {
            if let Some(live_ctx) = self.frame_ctx.clone() {
                crate::top_menu_bar::close_all_menu_popups(&live_ctx);
            }
        }
        crate::top_menu_bar::close_all_menu_popups(ctx);
        self.mcp_open_top_menu = None;
        self.mcp_open_top_menu_state = None;
        self.mcp_open_document_formatter = None;
    }

    /// Resolve the current MT-035 local undo target from shell pane focus first. `active_pane` covers
    /// every mounted surface (Code, Rich, Graph, Canvas, Atelier, Stage-hosting panes), whereas the
    /// editor widgets' bus focus publication covers only editor-owned/pop-out focus. Preferring the shell
    /// pane prevents stale Code/Rich ownership from stealing a Canvas/Stage undo after focus moves.
    fn undo_target_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let bus_owner =
            crate::interop::InteractionBus::with_try_lock(&bus, |b| b.focus_owner().cloned())
                .flatten();
        if let Some(popped_out) = self.focused_popout_pane(ctx) {
            return Some(popped_out);
        }
        if let Some((view_id, _)) = self.focused_handpick_note_binding() {
            return Some(Arc::from(view_id));
        }
        self.active_pane.clone().or(bus_owner)
    }

    /// The undo key of the document `pane_id` shows.
    fn undo_document_in(&self, pane_id: &PaneId) -> Option<PaneId> {
        let state = match self.editor_target_for_pane(pane_id)? {
            ActiveEditorTarget::Code => {
                return Some(self.code_panel_in(Some(pane_id)).1.undo_key());
            }
            ActiveEditorTarget::Rich => match self.note_view_in(pane_id) {
                Some((_, document_id)) => self
                    .editor_mounts
                    .rich_documents
                    .canonical_state_for_document(&document_id)?,
                None => self.editor_mounts.rich_documents.base_state(),
            },
        };
        let key = state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .document_owner()
            .undo_key();
        Some(key)
    }

    /// Tell the undo scope which document every pane shows, so Undo reaches no document out of sight.
    fn publish_undo_documents(&self, ctx: &egui::Context) {
        let shown: Vec<_> = self
            .tab_bar_states
            .keys()
            .cloned()
            .chain(self.focused_handpick_note_binding().map(|(view, _)| Arc::from(view)))
            .map(|pane_id: PaneId| {
                let document = self.undo_document_in(&pane_id);
                (pane_id, document)
            })
            .collect();
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            for (pane_id, document) in shown {
                b.show_undo_document(&pane_id, document);
            }
        });
    }

    /// Drop the undo history of a document that was closed.
    fn forget_undo_document(&self, document: &PaneId) {
        if let Some(ctx) = &self.frame_ctx {
            let bus = crate::interop::InteractionBus::get_or_init(ctx);
            crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                b.forget_undo_document(document);
            });
        }
    }

    fn undo_target_is_cross_only(&self, pane_id: &PaneId) -> bool {
        self.pane_type_for(pane_id)
            .as_ref()
            .is_some_and(Self::undo_surface_is_cross_only)
    }

    fn undo_surface_is_cross_only(pane_type: &PaneType) -> bool {
        matches!(pane_type, PaneType::AtelierEditor)
            || matches!(
                pane_type,
                PaneType::Placeholder(label)
                    if label == crate::editor_pane_factories::STAGE_PANE_LABEL
            )
    }

    /// WP-KERNEL-012 MT-069: whether the MT-035 unified-undo scope has an undoable action for the focused
    /// pane (or the cross-pane ring) — the live ENABLE PREDICATE for EDIT > Undo. Reads the SAME shared
    /// InteractionBus scope the keyboard Undo path mutates, so menu/keyboard enable state cannot diverge
    /// (RISK-002 / RISK-006). A contended bus lock reports `false` for this frame (re-evaluated next frame).
    fn editor_can_undo(&self, ctx: &egui::Context) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let target = self.undo_target_pane(ctx);
        let cross_only = target
            .as_ref()
            .is_some_and(|pane| self.undo_target_is_cross_only(pane));
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            let local = !cross_only
                && target
                    .as_ref()
                    .map(|p| b.undo_scope().can_undo_local(p))
                    .unwrap_or(false);
            local || b.undo_scope().can_undo_cross_pane()
        })
        .unwrap_or(false)
    }

    fn editor_can_cross_pane_undo(&self, ctx: &egui::Context) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            b.undo_scope().can_undo_cross_pane() || b.undo_scope().cross_pane_async_pending()
        })
        .unwrap_or(false)
    }

    /// WP-KERNEL-012 MT-069: whether the MT-035 unified-undo scope has a redoable action for the focused
    /// pane — the live ENABLE PREDICATE for EDIT > Redo (mirror of [`editor_can_undo`]).
    fn editor_can_redo(&self, ctx: &egui::Context) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let target = self.undo_target_pane(ctx);
        let cross_only = target
            .as_ref()
            .is_some_and(|pane| self.undo_target_is_cross_only(pane));
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            let local = !cross_only
                && target
                    .as_ref()
                    .map(|p| b.undo_scope().can_redo_local(p))
                    .unwrap_or(false);
            local || b.undo_scope().can_redo_cross_pane()
        })
        .unwrap_or(false)
    }

    /// MT-035 operator-facing inspector: the last ten focused-pane and cross-pane undo entries from the
    /// one shared scope. This is opened by both the static command palette and Edit menu command.
    fn render_undo_history_inspector(&mut self, ctx: &egui::Context) {
        if !self.undo_history_open {
            return;
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let target = self.undo_target_pane(ctx);
        let cross_only = target
            .as_ref()
            .is_some_and(|pane| self.undo_target_is_cross_only(pane));
        let snapshot = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            let pane = target;
            let (local, cross) = if cross_only {
                (
                    Vec::new(),
                    b.undo_scope().history_preview(&Arc::<str>::from(""), 10).1,
                )
            } else {
                pane.as_ref()
                    .map(|pane| b.undo_scope().history_preview(pane, 10))
                    .unwrap_or_else(|| {
                        (
                            Vec::new(),
                            b.undo_scope().history_preview(&Arc::<str>::from(""), 10).1,
                        )
                    })
            };
            (pane.map(|pane| pane.to_string()), local, cross)
        });
        let mut open = self.undo_history_open;
        centred(ctx, egui::Window::new("Undo History"))
            .id(egui::Id::new("undo-history-inspector"))
            .open(&mut open)
            .resizable(true)
            .show(ctx, |ui| match snapshot {
                Some((pane, local, cross)) => {
                    ui.heading(format!(
                        "Local — {}",
                        pane.as_deref().unwrap_or("no focused pane")
                    ));
                    if local.is_empty() {
                        ui.label("No local undo entries.");
                    } else {
                        for (index, description) in local.iter().enumerate() {
                            ui.label(format!("{}. {description}", index + 1));
                        }
                    }
                    ui.separator();
                    ui.heading("Cross-pane");
                    if cross.is_empty() {
                        ui.label("No cross-pane undo entries.");
                    } else {
                        for (index, description) in cross.iter().enumerate() {
                            ui.label(format!("{}. {description}", index + 1));
                        }
                    }
                }
                None => {
                    ui.label("Undo history is temporarily unavailable; retry next frame.");
                }
            });
        self.undo_history_open = open;
    }

    /// Build the per-frame [`MenuBarState`] the menu bar reads for checkmarks + enable/disable. `ctx` is
    /// threaded so the MT-069 editor enable predicates can read the live InteractionBus (unified-undo +
    /// clipboard) — the SAME shared state the keyboard paths mutate, so menu enable state never diverges.
    fn menu_bar_state(&self, ctx: &egui::Context) -> MenuBarState {
        let has_active_tab = self
            .module_target_pane()
            .and_then(|p| self.tab_bar_states.get(&p))
            .map(|bar| bar.active().is_some())
            .unwrap_or(false);
        let editor_enable = self.editor_menu_enable_context(ctx);
        MenuBarState {
            active_module: self.active_module(),
            theme_is_dark: self.current_theme == HsTheme::Dark,
            view_mode_is_nsfw: self.view_mode == ViewMode::Nsfw,
            project_drawer_open: self.left_rail_open,
            bottom_drawer_open: self.bottom_drawer_open,
            has_active_tab,
            // MT-069 editor enable predicates (live, read from the shared substrate).
            editor_available: editor_enable.editor_available,
            active_code_editor: editor_enable.active_code_editor,
            active_rich_editor: editor_enable.active_rich_editor,
            editor_can_undo: editor_enable.editor_can_undo,
            editor_can_cross_pane_undo: editor_enable.editor_can_cross_pane_undo,
            editor_can_redo: editor_enable.editor_can_redo,
            editor_can_paste: editor_enable.editor_can_paste,
            editor_can_save: editor_enable.editor_can_save,
            // MT-069 REMEDIATION: GO > Back/Forward reflect the LIVE jump-history state of the mounted
            // code panel (VS Code semantics — no fake-enable).
            editor_can_nav_back: editor_enable.editor_can_nav_back,
            editor_can_nav_forward: editor_enable.editor_can_nav_forward,
        }
    }

    /// The open panes for the WINDOW menu, in pane order. Equal titles are numbered.
    fn menu_windows(&self) -> Vec<MenuWindow> {
        let modules = self
            .editor_mounts
            .secondary
            .atelier_modules
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut panes: Vec<_> = self.tab_bar_states.iter().collect();
        panes.sort_by(|a, b| a.0.cmp(b.0));
        let titles: Vec<String> = panes
            .iter()
            .map(|(_, bar)| {
                bar.active()
                    .map_or("Empty pane".to_owned(), |tab| tab.label())
            })
            .collect();
        panes
            .iter()
            .enumerate()
            .map(|(index, (pane_id, _))| {
                let mut title = titles[index].clone();
                if titles.iter().filter(|other| **other == title).count() > 1 {
                    let number = titles[..=index]
                        .iter()
                        .filter(|other| **other == title)
                        .count();
                    title.push_str(&format!(" ({number})"));
                }
                if self.popout_manager.is_popped_out(pane_id) {
                    title.push_str(" - own window");
                }
                MenuWindow {
                    pane_id: (*pane_id).clone(),
                    module: modules.get(*pane_id).copied(),
                    title,
                    active: self.active_pane.as_ref() == Some(*pane_id),
                }
            })
            .collect()
    }

    /// Makes an open pane the active one and brings it, or its own window, to the front.
    fn bring_pane_to_front(&mut self, ctx: &egui::Context, pane_id: PaneId) -> bool {
        if !self.tab_bar_states.contains_key(&pane_id) {
            return false;
        }
        let author_id = crate::top_menu_bar::window_item_author_id(&pane_id);
        if let Some(popout) = self.popout_manager.get(&pane_id) {
            // A model's click reaches this frame as an AccessKit request. It must not take the
            // keyboard focus from the person at the computer.
            let by_model = ctx.input(|input| {
                input.events.iter().any(|event| {
                    matches!(event, egui::Event::AccessKitActionRequest(request)
                        if request.action == egui::accesskit::Action::Click)
                })
            });
            if !by_model {
                for command in [
                    egui::ViewportCommand::Minimized(false),
                    egui::ViewportCommand::Focus,
                ] {
                    ctx.send_viewport_cmd_to(popout.viewport_id, command);
                }
            }
        } else if let Some(owner) = &self.kumihimo_host {
            let mut owner = owner.lock().unwrap_or_else(|error| error.into_inner());
            if let Err(error) = owner.bring_to_front(&pane_id) {
                tracing::warn!(%error, "pane could not be brought to the front");
                return false;
            }
        }
        self.active_pane = Some(pane_id);
        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, &author_id);
        true
    }

    fn editor_menu_enable_context(
        &self,
        ctx: &egui::Context,
    ) -> crate::command_registry::EditorMenuEnableContext {
        let editor_available = self.editor_available();
        let active_editor_target = self.active_editor_target(ctx);
        let active_code_editor = active_editor_target == Some(ActiveEditorTarget::Code);
        let active_rich_editor = active_editor_target == Some(ActiveEditorTarget::Rich);
        let active_editor = active_code_editor || active_rich_editor;
        crate::command_registry::EditorMenuEnableContext {
            editor_available,
            active_code_editor,
            active_rich_editor,
            editor_can_undo: self.editor_can_undo(ctx),
            editor_can_cross_pane_undo: self.editor_can_cross_pane_undo(ctx),
            editor_can_redo: self.editor_can_redo(ctx),
            // The system clipboard can hold text of another program at any moment and is only read by a
            // paste itself, so Paste is available whenever an editor can take it.
            editor_can_paste: active_editor,
            editor_can_save: !active_editor && self.save_pane(ctx).is_some(),
            editor_can_nav_back: active_code_editor
                && self.active_mounted_code_panel().can_navigate_back(),
            editor_can_nav_forward: active_code_editor
                && self.active_mounted_code_panel().can_navigate_forward(),
        }
    }

    /// Read-only view of the left rail (tests assert the project tree / quick-links state).
    pub fn left_rail(&self) -> &LeftRail {
        &self.left_rail
    }

    /// The pane a module switch targets: the active pane if one is set, else the alphabetically-first
    /// pane that has a tab bar (the seeded default is `pane-a`). Mirrors the React `activePaneId`
    /// default — `setModule` always mutates exactly one pane, never zero. Returns `None` only when there
    /// are no panes at all (which the seeded shell never is), so a switch on an empty surface is a safe
    /// no-op rather than a panic.
    fn module_target_pane(&self) -> Option<PaneId> {
        if let Some(active) = &self.active_pane {
            if self.tab_bar_states.contains_key(active) {
                return Some(active.clone());
            }
        }
        // Deterministic fallback: the lowest pane id (BTree-style order) that owns a tab bar.
        self.tab_bar_states.keys().min().cloned()
    }

    /// Switch the active MODULE (MT-012), mirroring the React `setModule` (`app/src/App.tsx` lines
    /// 1463-1483) exactly:
    ///
    /// 1. set `active_module = module_id` (the switcher highlight);
    /// 2. on the ACTIVE pane only, rebuild its tab list to
    ///    `uniqueTabs([defaultTab, ...module.tabs, ...existing_pane_tabs])` and activate the module's
    ///    default tab.
    ///
    /// Returns `true` when state changed. Switching to the already-active module is a NO-OP that returns
    /// `false` (the contract's no-op acceptance criterion: no state change, no layout-save trigger). The
    /// save is NOT triggered synchronously here — the existing MT-006/MT-009 change-detector (which
    /// diffs the captured `layout_state` each frame) schedules the debounced save on the next frame, so
    /// rapid module clicks coalesce into one save rather than a save storm (red-team control).
    pub fn set_module(&mut self, module_id: ModuleId) -> bool {
        if self.module_switcher.active() == module_id {
            return false;
        }
        self.module_switcher.set_active(module_id);
        self.sync_atelier_module();

        // Mutate exactly the active (target) pane's tab bar.
        let Some(target) = self.module_target_pane() else {
            // No panes at all: the highlight moved but there is nothing to retab. Highlight already
            // changed above, so report a change so the (degenerate) state still persists.
            return true;
        };
        if let Some(bar) = self.tab_bar_states.get_mut(&target) {
            let start_tab = module_id.start_tab();
            let is_start = |tab: &&TabState| crate::module_switcher::is_module_page(tab, &start_tab);
            // The active tab stays when it is a start tab already, for example one of two open notes.
            let start_content = bar
                .active()
                .filter(is_start)
                .or_else(|| bar.tabs.iter().find(is_start))
                .and_then(|tab| tab.content_id.clone());
            // Rebuild the bar from the new tab list (pin-stabilize via TabBarState::new), then activate
            // the module's start tab.
            let mut rebuilt = TabBarState::new(
                target.clone(),
                crate::module_switcher::module_tab_list(module_id, &bar.tabs),
            );
            let start_index = rebuilt
                .tabs
                .iter()
                .position(|tab| tab.pane_type == start_tab && tab.content_id == start_content)
                .unwrap_or(0);
            rebuilt.activate(start_index);
            *bar = rebuilt;
        }
        true
    }

    /// MT-033: shows the Atelier item that a canvas card or a note chip stands for: an intake item in
    /// its batch, every other one in CastKit.
    fn open_atelier_item(&mut self, item: &crate::interop::AtelierRef) {
        let intake = item.item_kind == crate::interop::AtelierItemKind::Media
            && !item.item_id.starts_with("atelier://");
        let module = if intake {
            self.atelier_side_panel
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reveal_item(&item.item_id);
            // The side panel is beside the board; CKC and INGEST show it on their own page instead.
            if !matches!(self.module_switcher.active(), ModuleId::Ckc | ModuleId::Ingest) {
                self.set_atelier_panel_open(true);
                return;
            }
            ModuleId::Ingest
        } else {
            self.editor_mounts.secondary.atelier_panel.open_atelier_item(item);
            ModuleId::Ckc
        };
        self.set_module(module);
        self.open_content_on_active_pane(module.start_tab(), None);
        self.sync_atelier_module();
    }

    fn sync_atelier_module(&self) {
        let module = self.module_switcher.active();
        let Some(target) = self.module_target_pane() else {
            return;
        };
        self.editor_mounts.secondary.atelier_modules.lock()
            .unwrap_or_else(|p| p.into_inner()).insert(target, module);
        self.sync_atelier_tab(module);
    }

    fn sync_atelier_tab(&self, module: ModuleId) {
        let tab = match module {
            ModuleId::Ckc => Some(crate::atelier_panel::AtelierPanelTab::CastkitCodex),
            ModuleId::Ingest => Some(crate::atelier_panel::AtelierPanelTab::Ingest),
            _ => None,
        };
        if let Some(tab) = tab {
            self.editor_mounts.secondary.atelier_panel.set_active_tab(tab);
        }
    }

    fn rebind_atelier_client(&self, client: Option<crate::backend_client::AtelierClient>) {
        let client = client.filter(|_| {
            self.local_account.context()
                .is_some_and(|context| context.is_active())
        });
        let was_bound = self.editor_mounts.secondary.atelier_client_bound
            .swap(client.is_some(), std::sync::atomic::Ordering::AcqRel);
        if client.is_none() && !was_bound {
            return;
        }
        self.atelier_side_panel.lock()
            .unwrap_or_else(|p| p.into_inner())
            .rebind_client(client.clone());
        self.editor_mounts.secondary.atelier_panel.rebind_client(client);
    }

    /// Build the live ACTIVE-WINDOW quick-link entries (MT-014) from the current pane tab bars: one
    /// [`crate::quick_links::QuickLinkEntry`] per open tab, with `is_active` set on each pane's active
    /// tab so the rail's collapsed view shows only the active tabs. The owning project name is the
    /// active project's display name from the project-tab strip (all seeded panes belong to the active
    /// project in this WP; a future multi-project-pane MT can vary it per pane). Panes are visited in
    /// stable id order (BTreeMap-style) so the list is deterministic frame-to-frame.
    fn build_quick_link_entries(&self) -> Vec<crate::quick_links::QuickLinkEntry> {
        let project_name = self.workspaces.list
            .projects()
            .iter()
            .find(|p| p.id == self.active_project_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| self.active_project_id.clone());

        let mut pane_ids: Vec<&PaneId> = self.tab_bar_states.keys().collect();
        pane_ids.sort();
        let mut entries = Vec::new();
        for pane_id in pane_ids {
            let Some(bar) = self.tab_bar_states.get(pane_id) else {
                continue;
            };
            for (index, tab) in bar.tabs.iter().enumerate() {
                entries.push(crate::quick_links::QuickLinkEntry {
                    pane_id: pane_id.clone(),
                    tab_index: index,
                    project_name: project_name.clone(),
                    tab_label: tab.label(),
                    pane_type: tab.pane_type.clone(),
                    is_active: index == bar.active_index,
                });
            }
        }
        entries
    }

    /// Apply a left-rail event (MT-014) against the live shell state (single source of truth). Returns
    /// `true` if the event changed app state (so the caller can request a repaint + let the layout
    /// change-detector schedule a save). Mirrors the React handlers the WorkspaceSidebar/App wired:
    /// document/canvas open -> open a tab on the active pane; quick-link click -> focus pane + activate
    /// tab; stash/rail toggles -> flip the persisted drawer flags; agenda/mail/notes -> open the tab.
    fn apply_left_rail_event(&mut self, ctx: &egui::Context, event: LeftRailEvent) -> bool {
        let changed = match event {
            LeftRailEvent::OpenDocument(doc_id) => {
                self.open_content_on_active_pane(PaneType::LoomWikiPage, Some(doc_id))
            }
            LeftRailEvent::OpenBookmark {
                document_id,
                block_id,
            } => {
                // Mirror React `handleOpenBookmark`: a document pin opens as that note; otherwise the pinned
                // Loom block opens on the LoomBlock surface.
                match document_id {
                    Some(doc_id) => {
                        self.open_content_on_active_pane(PaneType::LoomWikiPage, Some(doc_id))
                    }
                    None => self.open_content_on_active_pane(PaneType::LoomBlock, Some(block_id)),
                }
            }
            LeftRailEvent::CopyPath(id) => {
                // Copy the row's stable id/path to the clipboard via egui's output clipboard (no
                // backend). This is the externally-visible result — the clipboard now holds the id.
                ctx.copy_text(id);
                true
            }
            LeftRailEvent::RenameBlock {
                block_id,
                current_title,
                expected_updated_at,
            } => {
                let target = Target { kind: Kind::Block, id: block_id, expected_updated_at };
                self.rename.acts.push(Act::Open { target, title: current_title });
                true
            }
            LeftRailEvent::RenameDocument {
                document_id,
                current_title,
                expected_updated_at,
            } => {
                let target = Target { kind: Kind::Document, id: document_id, expected_updated_at };
                self.rename.acts.push(Act::Open { target, title: current_title });
                true
            }
            LeftRailEvent::RouteToStage { document_id, title } => {
                // MT-033 (E5 — route-to-Stage) named context-menu surface: "Route to Stage" on a Document
                // row STAGES the document on the shared MT-031 InteractionBus and dispatches the
                // Route-to-Stage command (registering it idempotently first). `drive_ckc_interop` DRAINS
                // the staged content into the mounted Stage pane next frame and opens it — so the
                // context-menu path produces a visible result, not a silent no-op. The Stage pane displays
                // the document's identity (title + id); deeper Stage capture/embed-back is E10 (MT-066).
                let content =
                    StageContent::Document(crate::rich_editor::save::save_manager::RichDocLoad {
                        rich_document_id: document_id,
                        doc_version: 0,
                        title,
                        content_json: None,
                        updated_at: None,
                    });
                let retained = content.clone();
                let causal_action_id = format!("stage-route-{}", uuid::Uuid::now_v7().simple());
                let retained_route = crate::interop::PendingStageRoute::new(
                    retained,
                    content.content_kind(),
                    Some(causal_action_id.clone()),
                    "left-rail",
                    self.active_project_id.clone(),
                );
                let bus = crate::interop::InteractionBus::get_or_init(ctx);
                let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                    bus.register_route_to_stage_command();
                    bus.route_to_stage_correlated(ctx, content, Some(&causal_action_id))
                });
                match dispatched {
                    Some(true) => true,
                    Some(false) | None => {
                        if let Ok(mut stage) = self.stage_pane.lock() {
                            stage.set_route_busy(retained_route);
                        }
                        self.open_stage_surface(ctx);
                        true
                    }
                }
            }
            LeftRailEvent::OpenModuleTab(pane_type) => {
                self.open_content_on_active_pane(pane_type, None)
            }
            LeftRailEvent::FocusPaneTab { pane_id, tab_index } => {
                self.active_pane = Some(pane_id.clone());
                if let Some(bar) = self.tab_bar_states.get_mut(&pane_id) {
                    bar.activate(tab_index);
                    return true;
                }
                false
            }
            LeftRailEvent::ToggleStash => {
                self.bottom_drawer_open = !self.bottom_drawer_open;
                true
            }
            LeftRailEvent::ToggleRail => {
                self.left_rail_open = !self.left_rail_open;
                true
            }
            LeftRailEvent::RetryProjectTree => {
                if let Some(handle) = self.runtime_handle.clone() {
                    self.left_rail.project_tree.retry(&handle);
                }
                false
            }
        };
        if changed { self.left_rail.project_tree.cabinet_acknowledge_read(); }
        changed
    }

    fn dispatch_backlink_open_through_bus(
        &mut self,
        ctx: &egui::Context,
        source_document_id: &str,
    ) -> bool {
        let event = crate::rich_editor::wikilinks::inline_view::EditorEvent::BacklinkActivated {
            source_document_id: source_document_id.to_owned(),
        };
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let dispatched = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            b.register_open_document_command();
            crate::rich_editor::wikilinks::backlinks_panel::dispatch_backlink_open(ctx, b, &event)
        })
        .flatten();
        if dispatched.is_none() {
            self.quick_switcher_nav_status = Some(format!(
                "Backlink open '{source_document_id}': OpenDocument bus unavailable; retrying"
            ));
            return false;
        }
        true
    }

    fn retry_pending_backlink_open_events(&mut self, ctx: &egui::Context) {
        if self.pending_backlink_open_retry.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.pending_backlink_open_retry);
        while let Some(source_document_id) = pending.pop_front() {
            if !self.dispatch_backlink_open_through_bus(ctx, &source_document_id) {
                self.pending_backlink_open_retry
                    .push_back(source_document_id);
                self.pending_backlink_open_retry.extend(pending);
                ctx.request_repaint();
                return;
            }
        }
    }

    fn drain_code_editor_commands(
        &mut self,
        ctx: &egui::Context,
        allowed_panes: Option<&std::collections::HashSet<PaneId>>,
    ) {
        let mut commands: Vec<_> = self.deferred_code_commands.drain(..).collect();
        while let Ok(command) = self.editor_mounts.command_rx.try_recv() {
            commands.push(command);
        }
        let mut ready = Vec::new();
        for command in commands {
            let allowed = allowed_panes.is_none_or(|panes| {
                command
                    .pane_id
                    .as_ref()
                    .is_some_and(|pane_id| panes.contains(pane_id))
            });
            if allowed {
                ready.push(command);
            } else {
                self.deferred_code_commands.push_back(command);
            }
        }
        if ready.is_empty() {
            return;
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        if let Some(rt) = self.runtime_handle.clone() {
            crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                b.set_undo_runtime(rt);
                b.register_undo_commands();
            });
        }
        for command in ready {
            if !self.code_command_source_is_open(&command) {
                tracing::debug!(document_id = %command.document_id, pane_id = ?command.pane_id, "ignored command from a closed code tab");
                continue;
            }
            let action = command.action;
            let document_id = command.document_id;
            match action {
                CodeEditorAction::OpenCommandPalette => self.open_command_palette(),
                CodeEditorAction::Save => {
                    self.last_editor_command = Some(CodeEditorAction::Save);
                    let panel = if document_id.is_empty() {
                        Some(self.editor_mounts.code_documents.base_panel())
                    } else {
                        self.mounted_code_panel_for_content_id(&document_id)
                    };
                    if let Some(panel) = panel {
                        if self.code_saves.note_blocks.bound.contains_key(&document_id) {
                            self.save_note_block(&document_id, panel, ctx);
                        } else {
                            self.save_code_document(&document_id, panel, ctx);
                        }
                    } else {
                        tracing::debug!(%document_id, "ignored code save from a closed document");
                    }
                }
                CodeEditorAction::Undo => {
                    crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                        if let Some(pane_id) = self
                            .pane_for_active_code_content_id(&document_id)
                            .or_else(|| b.focus_owner().cloned())
                        {
                            let _ = b.undo(&pane_id);
                        } else {
                            let _ = b.undo_cross_pane();
                        }
                    });
                    ctx.request_repaint();
                }
                CodeEditorAction::Redo => {
                    crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                        if let Some(pane_id) = self
                            .pane_for_active_code_content_id(&document_id)
                            .or_else(|| b.focus_owner().cloned())
                        {
                            let _ = b.redo(&pane_id);
                        } else {
                            let _ = b.redo_cross_pane();
                        }
                    });
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
    }

    fn drive_popout_code_editor_mounts(
        &mut self,
        ctx: &egui::Context,
        popout_documents: &std::collections::HashSet<String>,
        popout_panes: &std::collections::HashSet<PaneId>,
    ) {
        if self.capturing_snapshot || popout_documents.is_empty() {
            return;
        }
        self.note_code_in_front();
        self.follow_code_jumps(ctx, Some(popout_documents));
        self.take_opened_code(ctx);
        self.drain_code_editor_commands(ctx, Some(popout_panes));
        self.take_code_saves(ctx);
        self.show_unsaved_code_tabs();
    }

    fn drive_editor_mounts(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        self.retry_pending_backlink_open_events(ctx);
        self.take_code_saves(ctx);
        self.show_unsaved_code_tabs();
        self.note_code_in_front();

        self.follow_code_jumps(ctx, None);
        self.take_opened_code(ctx);

        // ── WP-KERNEL-012 wave-6 (S6 item 2 / MT-009 wire-up): the rich-editor save-conflict dialog's
        // "Open merge" button raises a request in egui memory (it cannot reach `diff_slot` from the rich
        // pane host). Drain it here and build the REAL server-vs-local diff into `diff_slot`, opening the
        // Diff/Merge pane — the same route the palette `View: Diff / Merge` command uses. Once per click.
        if crate::rich_editor::save::conflict_ui::take_open_merge_request(ctx) {
            self.open_diff_from_save_conflict();
            ctx.request_repaint();
        }

        self.drain_code_editor_commands(ctx, None);
        self.take_code_saves(ctx);
        self.show_unsaved_code_tabs();

        // ── 2. Rich pane event queue (Wikilink / Backlink / Tag activated) ──────────────────────────
        let mut events = self.editor_mounts.rich_events.take();
        events.extend(self.take_journal_editor_events());
        for routed_event in events {
            let origin_rich_view = (routed_event.pane_id, routed_event.document_id);
            use crate::rich_editor::wikilinks::inline_view::EditorEvent;
            match routed_event.event {
                EditorEvent::CodeBlockOpenRequested {
                    document_id,
                    document_snapshot,
                    block_path,
                    language,
                    code,
                } => {
                    let content_id = code_path::note_block_key(&document_id, &block_path);
                    let existing = self
                        .mounted_code_panel_for_content_id(&content_id)
                        .zip(self.code_saves.note_blocks.bound.get(&content_id).cloned());
                    if let Some((panel, binding)) = existing {
                        let clean = panel.saved_buffer_version() == panel.buffer_version();
                        let canonical_changed = binding.expected_note
                            != document_snapshot
                            || binding.expected_text != code;
                        if clean
                            && canonical_changed
                            && !self.code_saves.note_blocks.saving.contains_key(&content_id)
                        {
                            if let Some(replaced) = self
                                .editor_mounts
                                .code_documents
                                .remove_document(&content_id)
                            {
                                self.forget_undo_document(&replaced.undo_key());
                            }
                            self.code_saves.note_blocks.bound.remove(&content_id);
                        } else if canonical_changed {
                            self.quick_switcher_nav_status = Some(
                                "Code block changed in the note while its Code Editor buffer has local edits; save is blocked until reconciled"
                                    .to_owned(),
                            );
                        }
                    }
                    self.code_saves.note_blocks.bound
                        .entry(content_id.clone())
                        .or_insert_with(|| code_saving::NoteBlock {
                            document_id: document_id.clone(),
                            path: block_path.clone(),
                            expected_note: document_snapshot,
                            expected_text: code.clone(),
                        });
                    self.editor_mounts.code_documents.insert_rich_code_block(
                        content_id.clone(),
                        &language,
                        &code,
                    );
                    let block_label = block_path
                        .iter()
                        .map(|index| index.saturating_add(1).to_string())
                        .collect::<Vec<_>>()
                        .join(".");
                    let label = format!("Code block {block_label}");
                    if self
                        .open_navigator_tab(PaneType::CodeSymbol, content_id, &label)
                        .is_some()
                    {
                        self.quick_switcher_nav_status = None;
                    } else {
                        self.quick_switcher_nav_status =
                            Some("Code Editor pane is not mounted".to_owned());
                    }
                    ctx.request_repaint();
                }
                EditorEvent::NoteEmbedActivated { embed, context } => {
                    let result = self.open_note_embed(origin_rich_view, embed, context);
                    use crate::diagnostics::gui_events::{record_gui_observation, GuiDiagnosticOperation, GuiDiagnosticPhase};
                    let _ = record_gui_observation(GuiDiagnosticOperation::NoteEmbedAction,
                        if result.is_ok() { GuiDiagnosticPhase::Pending } else { GuiDiagnosticPhase::Rejected });
                    self.quick_switcher_nav_status = result.err();
                    ctx.request_repaint();
                }
                EditorEvent::NoteReferenceActivated { reference } => {
                    self.quick_switcher_nav_status = self.open_note_reference(origin_rich_view, reference).err();
                    ctx.request_repaint();
                }
                EditorEvent::WikilinkActivated {
                    ref_kind,
                    ref_value,
                    resolved,
                } => {
                    // Route through the MT-030 ShellNavigator: a note/document target opens the rich
                    // editor; a CODE ref routes through the MT-034 open-code-symbol bridge to the code
                    // editor (previously mis-routed to open_loom_block — the audited live dead-end); a
                    // LOCUS ref routes through the MT-068 open-locus-ref bridge to the WP/MT seams; any
                    // other ref kind opens as a Loom block reference (the same routing the search panes
                    // use). The editor enqueues even an unresolved link so the shell can surface a
                    // status rather than silently no-op (the `pending_events` contract).
                    // MT-033: the chip of an Atelier item opens that item, as its canvas card does.
                    if let Some(item) = crate::interop::AtelierRef::from_link(&ref_kind, &ref_value) {
                        self.quick_switcher_nav_status = None;
                        self.open_atelier_item(&item);
                        ctx.request_repaint();
                        continue;
                    }
                    self.nav_pending_label = Some(ref_value.clone());
                    let outcome = match ref_kind.as_str() {
                        "note" | "file" | "doc" | "document" => {
                            crate::quick_switcher::ShellNavigator::open_document(self, &ref_value)
                        }
                        kind if kind == crate::interop::cross_ref::CODE_REF_KIND => {
                            // MT-034: stage + dispatch through the ONE named cross-pane command (the
                            // same bridge the interconnect tests prove), then drain the staged symbol
                            // THIS frame and route it to the mounted code pane.
                            let event = EditorEvent::WikilinkActivated {
                                ref_kind: ref_kind.clone(),
                                ref_value: ref_value.clone(),
                                resolved,
                            };
                            let bus = crate::interop::InteractionBus::get_or_init(ctx);
                            let staged = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                                b.register_open_code_symbol_command();
                                crate::interop::cross_ref::dispatch_code_ref_open(ctx, b, &event);
                                b.take_pending_code_symbol()
                            })
                            .flatten();
                            match staged {
                                Some(symbol_entity_id) => self.open_code_symbol_from_note(
                                    &symbol_entity_id,
                                    origin_rich_view.clone(),
                                ),
                                // Bus contended this frame: the dispatch did not stage; fall back to
                                // routing the raw ref directly so the click is never dropped.
                                None => self.open_code_symbol_from_note(
                                    &ref_value,
                                    origin_rich_view.clone(),
                                ),
                            }
                        }
                        kind if kind == crate::interop::locus_interop::LOCUS_REF_KIND => {
                            // MT-068: stage + dispatch the original-case canonical Locus URI, then drain
                            // + route it THIS frame through the WP/MT navigator seams.
                            let event = EditorEvent::WikilinkActivated {
                                ref_kind: ref_kind.clone(),
                                ref_value: ref_value.clone(),
                                resolved,
                            };
                            let bus = crate::interop::InteractionBus::get_or_init(ctx);
                            let staged = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                                b.register_open_locus_ref_command();
                                crate::interop::cross_ref::dispatch_locus_ref_open(ctx, b, &event);
                                b.take_pending_locus_ref()
                            })
                            .flatten();
                            let target = staged.unwrap_or_else(|| ref_value.clone());
                            // The command bridge stages the original-case canonical URI because the
                            // stored Locus IDs are case-sensitive strings. Prefer the raw chip value so this direct
                            // drain retains authored identity too; use the staged value as a defensive parse
                            // fallback. The parsed record still carries its normalized lookup/correlation key.
                            let parsed = crate::interop::locus_interop::parse_locus_ref(&ref_value)
                                .or_else(|| {
                                    crate::interop::locus_interop::parse_locus_ref(&target)
                                });
                            match parsed {
                                Some(locus) => {
                                    self.emit_locus_interop_events(ctx, locus.clone());
                                    let locus_outcome = match locus.kind {
                                        crate::interop::locus_interop::LocusRefKind::WorkPacket => {
                                            crate::quick_switcher::ShellNavigator::open_work_packet(
                                                self, &locus.id,
                                            )
                                        }
                                        crate::interop::locus_interop::LocusRefKind::Microtask => {
                                            crate::quick_switcher::ShellNavigator::open_micro_task(
                                                self, &locus.id, None,
                                            )
                                        }
                                    };
                                    // MT-068 V5: record the EXACT navigation this activation performed so
                                    // the durable Locus completion observer terminalizes against a real
                                    // routed identity rather than the click merely being consumed. Only a
                                    // successful `Opened` outcome is recorded; any other outcome leaves the
                                    // previous routed identity untouched and the observer times out into a
                                    // TYPED rejection.
                                    if matches!(
                                        locus_outcome,
                                        crate::quick_switcher::NavDispatchOutcome::Opened { .. }
                                    ) {
                                        self.observed.routed_locus =
                                            Some(routed_locus_ref(&locus));
                                    }
                                    locus_outcome
                                }
                                // Unparseable locus ref: open as a Loom block reference so the click
                                // surfaces a typed status rather than silently dropping.
                                None => crate::quick_switcher::ShellNavigator::open_loom_block(
                                    self, &target,
                                ),
                            }
                        }
                        _ => {
                            crate::quick_switcher::ShellNavigator::open_loom_block(self, &ref_value)
                        }
                    };
                    self.nav_pending_label = None;
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                EditorEvent::BacklinkActivated { source_document_id } => {
                    // MT-032: backlink rows use the same named command path as NoteRefs and tests:
                    // EditorEvent::BacklinkActivated -> dispatch_backlink_open -> CMD_OPEN_DOCUMENT
                    // -> InteractionBus.pending_navigation -> drive_ckc_interop -> ShellNavigator.
                    // Do not direct-open here, or the shared command bus becomes test-only again.
                    if !self.dispatch_backlink_open_through_bus(ctx, &source_document_id) {
                        self.pending_backlink_open_retry
                            .push_back(source_document_id);
                    }
                    ctx.request_repaint();
                }
                EditorEvent::TransclusionOpenRequested { ref_value } => {
                    self.nav_pending_label = Some(ref_value.clone());
                    let outcome =
                        crate::quick_switcher::ShellNavigator::open_loom_block(self, &ref_value);
                    self.nav_pending_label = None;
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                EditorEvent::TagActivated { reference } => {
                    self.follow_tag(&reference);
                    ctx.request_repaint();
                }
                EditorEvent::CreateNote { .. } => {
                    // Create-from-unresolved-link is owned by the editor's own async intent handler
                    // (MT-057 dispatch_create_note); the shell does not double-handle it here.
                }
            }
        }

        // ── 3. Code pane 'Create note from link' (WP-KERNEL-012 W3 / MT-070+MT-057): the HOST drain ──
        // Synchronize every mounted code document with the rich editor's workspace resolver. Until a
        // seed succeeds, panels receive None and keep the action disabled; this closes the load/error
        // race where a syntactic link could create a duplicate of an existing note.
        let rich_state = self.active_rich_state();
        let resolver_index = rich_state.lock().ok().and_then(|state| {
            state
                .wikilinks
                .is_resolver_index_ready()
                .then(|| state.wikilinks.resolver_index.clone())
        });
        for panel in self.editor_mounts.code_documents.panels() {
            panel.set_wikilink_resolver_index(resolver_index.clone());
        }

        // The code editor's context-menu confirm staged the `[[title]]` under the caret
        // (`CodeEditorPanel::stage_create_note_from_link`); previously `take_pending_create_note_link`
        // had ZERO product callers, so the confirmed entry silently dropped the intent (the R2 audit
        // finding). Drain it here and route the title into the SAME MT-057 create path the rich
        // editor's chip-click uses: the mounted rich state's `WikilinkRuntime::dispatch_create_note`
        // (the off-thread `POST /knowledge/documents` via the MT-037 binding, duplicate-in-flight
        // guarded — MC-001; the outcome lands in the create cell the mounted rich render drains, which
        // also inserts the new title into the shared resolver index). No second create path is forked.
        for panel in self.editor_mounts.code_documents.panels() {
            let Some(title) = panel.take_pending_create_note_link() else {
                continue;
            };
            let outcome = rich_state.lock().map(|mut state| {
                if !state.wikilinks.is_resolver_index_ready() {
                    return Err("workspace resolver is not ready".to_owned());
                }
                match crate::rich_editor::wikilinks::resolver::resolve_wikilink(
                    &state.wikilinks.resolver_index,
                    &title,
                ) {
                    crate::rich_editor::wikilinks::resolver::WikilinkResolution::Resolved {
                        ..
                    } => return Err("link already resolves to an existing note".to_owned()),
                    crate::rich_editor::wikilinks::resolver::WikilinkResolution::Ambiguous {
                        document_ids,
                        ..
                    } => {
                        return Err(format!(
                            "link title is ambiguous across {} existing notes",
                            document_ids.len()
                        ));
                    }
                    crate::rich_editor::wikilinks::resolver::WikilinkResolution::Unresolved {
                        ..
                    } => {}
                }
                state
                    .wikilinks
                    .dispatch_create_note(&title)
                    .then_some(())
                    .ok_or_else(|| "already in flight, or no workspace/runtime bound".to_owned())
            });
            match outcome {
                Ok(Ok(())) => {
                    self.quick_switcher_nav_status =
                        Some(format!("Creating note '{title}' from unresolved link"));
                }
                Ok(Err(reason)) => {
                    self.quick_switcher_nav_status =
                        Some(format!("Create note '{title}': not dispatched ({reason})"));
                }
                Err(_) => {
                    self.quick_switcher_nav_status = Some(format!(
                        "Create note '{title}': not dispatched (rich editor state unavailable)"
                    ));
                }
            }
            ctx.request_repaint();
        }

        // Shell-owned create delivery: drain regardless of whether the rich tab is visible, then consume
        // the one-shot success/failure projection. Rendering is never async completion authority.
        let mut created_document = None;
        let mut create_failure = None;
        for rich_state in self.editor_mounts.rich_documents.states().into_iter().chain(self.journal_editor()) {
            if let Ok(mut state) = rich_state.lock() {
                state.drain_create_note_outcome_for_host();
                if created_document.is_none() {
                    if let Some((document_id, title, created)) =
                        state.take_created_document_navigation()
                    {
                        // A successful in-session create is immediately inserted into this runtime's
                        // resolver. Carry that complete index across the automatic navigation so the
                        // new per-document view does not forget notes created moments earlier while a
                        // background enumeration catches up.
                        created_document = Some((
                            document_id,
                            title,
                            created,
                            state.wikilinks.resolver_index.clone(),
                        ));
                    }
                }
                create_failure = create_failure.or_else(|| state.take_create_note_failure());
            }
        }
        if let Some((document_id, title, created, resolver_index)) = created_document {
            if self.open_content_on_active_pane(PaneType::LoomWikiPage, Some(document_id.clone())) {
                // The create outcome originates on the previously mounted rich state (often the
                // untitled editor), but successful navigation immediately swaps the pane to the new
                // file-backed state. Preserve the typed creation receipt on that destination state so
                // operators/agents can still observe the completed action after navigation rather
                // than losing its AccessKit marker with the source view.
                if let Some(pane_id) = self.active_pane.clone() {
                    let destination = self
                        .editor_mounts
                        .rich_documents
                        .state_for_view(Some(&document_id), pane_id.as_ref());
                    let mut destination = destination.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(runtime) = self.runtime_handle.clone() {
                        destination.set_wikilink_context_with_base_url(
                            self.active_project_id.clone(),
                            document_id.clone(),
                            runtime,
                            self.rich_doc_base_url.clone(),
                        );
                    }
                    destination.wikilinks.resolver_index = resolver_index;
                    destination.last_slash_created_document =
                        Some((document_id.clone(), title.clone(), created));
                }
                self.quick_switcher_nav_status = Some(if created {
                    format!("Created and opened rich note '{title}' ({document_id})")
                } else {
                    format!("Opened existing rich note '{title}' ({document_id})")
                });
            } else {
                self.quick_switcher_nav_status = Some(if created {
                    format!(
                        "Created rich note '{title}' ({document_id}), but no pane accepted navigation"
                    )
                } else {
                    format!(
                        "Reused existing rich note '{title}' ({document_id}), but no pane accepted navigation"
                    )
                });
            }
            ctx.request_repaint();
        } else if let Some(reason) = create_failure {
            self.quick_switcher_nav_status = Some(reason);
            ctx.request_repaint();
        }

        // ── WP-KERNEL-012 MT-008 REMEDIATION: LSP document sync (didOpen on load / didChange on edit) ─
        self.drive_lsp_document_sync();

        // ── WP-KERNEL-012 MT-080: drain the SECONDARY mounted panes' outbound event queues ────────────
        self.drive_secondary_mounts(ctx);

        // ── WP-KERNEL-012 MT-021/026/060/062 REMEDIATION: the graph/canvas/outgoing-links data feeds ──
        self.drive_graph_and_canvas_feeds(ctx);
    }

    /// WP-KERNEL-012 MT-080 (E11 host-mount, part 2): drain the SECONDARY mounted panes' outbound event
    /// queues each frame and route each through the EXISTING shell paths. Mirrors `drive_editor_mounts`'s
    /// drain discipline (drained AFTER the pane host so a gesture handled THIS frame is routed THIS frame;
    /// skipped during a snapshot-capture pass so the throwaway capture context stays side-effect-free).
    ///
    /// The five live routes:
    /// 1. **Canvas events** (AC-080-2 / MT-061). A `ResizePlacement`/`AssignSection` maps to the EXISTING
    ///    `CanvasBoardClient` PATCH (resize / group / clear-group); the host dispatches it + re-fetches the
    ///    board. An `EditTextCard`/`TextCardEditBlocked` has no bindable persistence route, so it stays the
    ///    honest typed blocker (no fake write). The live PATCH round-trip is `NEEDS_MANAGED_RESOURCE_PROOF`
    ///    (needs a live SurrealDB board) — the host wiring is proven; the DB write is gated.
    /// 2. **Graph depth** (AC-080-3 / MT-060). A `GraphEvent::DepthChanged { depth }` re-fires the
    ///    depth-parameterized `graph/local` (`fetch_local_with_depth`) carrying the NEW `max_depth`;
    ///    `OpenNode`/`SelectNode` route to the active pane open path.
    /// 3. **Outgoing-links nav** (AC-080-5 / MT-062). A clicked link routes to the MT-030 nav bus.
    /// 4. **Relevant-memory nav** (AC-080-5 / MT-063). A "Go to source" click routes to the nav bus; the
    ///    FEMS read route is ABSENT, so the panel shows the `EndpointMissing` empty-state (surfaced once).
    /// 5. **Daily-journal date** (AC-080-5 / MT-067). A `DateNavigated` maps to `open_or_create_daily_note`.
    ///
    /// Snapshot the retained target before off-thread Stage IO. The prepared result returns to the UI
    /// queue, where epoch + canonical live target are revalidated immediately before final mutation.
    fn stage_embed_back_inputs(&self) -> Option<crate::stage_pane::EmbedTarget> {
        self.stage_embed_target.clone()
    }

    /// Apply off-thread Stage IO completions on the UI authority. Target epoch/liveness is checked in
    /// the same frame turn as the final rich/Stage mutation; stale owned Canvas work is compensated
    /// before the in-flight latch is released.
    fn drain_stage_embed_ui_completions(&mut self, ctx: &egui::Context) {
        let completions = {
            let mut queue = self
                .stage_embed_ui_queue
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *queue)
        };
        for completion in completions {
            match completion {
                StageEmbedUiCompletion::Compensation {
                    _in_flight_lease,
                    target_pane,
                    result,
                } => {
                    if let Ok(mut pane) = self.stage_pane.lock() {
                        pane.last_embed_back = Some(match result {
                            Ok(()) => crate::stage_pane::EmbedBackOutcome::TargetGone {
                                pane_id: target_pane,
                            },
                            Err(error) => crate::stage_pane::EmbedBackOutcome::Failed(format!(
                                "Stage target changed and stale Canvas placement cleanup failed: {error}"
                            )),
                        });
                    }
                    ctx.request_repaint();
                }
                StageEmbedUiCompletion::Ledger {
                    mut pending,
                    result,
                } => {
                    let ui_is_current =
                        self.active_project_id.as_str() == pending.workspace_id.as_str()
                            && self
                                .stage_embed_target_epoch
                                .load(std::sync::atomic::Ordering::Acquire)
                                == pending.target_epoch
                            && self.stage_embed_target.as_ref().is_some_and(|target| {
                                target.pane_id() == pending.target_pane.as_str()
                            });
                    match result {
                        Ok(acknowledged) => {
                            debug_assert_eq!(
                                acknowledged.event_id, pending.receipt.event_id,
                                "Stage ledger acknowledgement must preserve immutable event identity"
                            );
                            if ui_is_current {
                                if let Ok(mut pane) = self.stage_pane.lock() {
                                    pane.last_embed_back =
                                        Some(crate::stage_pane::EmbedBackOutcome::Embedded {
                                            artifact_id: pending.artifact_id,
                                            sha256: pending.sha256,
                                            target_pane: pending.target_pane,
                                        });
                                }
                            }
                            // `pending` (and its in-flight lease) drops only after exact acknowledgement.
                        }
                        Err(error) if stage_ledger_error_requires_retention(&error) => {
                            pending.last_error = Some(error.clone());
                            if ui_is_current {
                                if let Ok(mut pane) = self.stage_pane.lock() {
                                    pane.last_embed_back =
                                        Some(crate::stage_pane::EmbedBackOutcome::LedgerPending {
                                            artifact_id: pending.artifact_id.clone(),
                                            sha256: pending.sha256.clone(),
                                            target_pane: pending.target_pane.clone(),
                                            event_id: pending.receipt.event_id.clone(),
                                            error: error.to_string(),
                                        });
                                }
                            }
                            // Retain the exact emitter+event+lease. The next Stage action retries this
                            // receipt before any new capture is permitted.
                            self.stage_embed_ledger_retry = Some(pending);
                        }
                        Err(_) => {
                            unreachable!("every post-save ledger error retains the exact receipt")
                        }
                    }
                    ctx.request_repaint();
                }
                StageEmbedUiCompletion::RouteLedger {
                    receipt,
                    emitter,
                    result,
                } => {
                    if let Some(retry_completion) = apply_stage_route_ledger_completion(
                        ctx,
                        &self.stage_pane,
                        receipt,
                        emitter,
                        result,
                    ) {
                        self.stage_embed_ui_queue
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .push(retry_completion);
                    }
                    ctx.request_repaint();
                }
                StageEmbedUiCompletion::Prepared(prepared) => {
                    let PreparedStageEmbed {
                        in_flight_lease,
                        launch_runtime,
                        target,
                        target_epoch,
                        workspace_id,
                        causal_action_id,
                        fetch_result,
                        canvas_inserted,
                        canvas_created,
                        event_emitter,
                    } = prepared;
                    let mut in_flight_lease = Some(in_flight_lease);
                    let target_is_current = self
                        .stage_embed_target_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
                        == target_epoch
                        && self.stage_embed_target.as_ref() == Some(&target)
                        && self.retained_stage_embed_target_is_live(&target);
                    if !target_is_current {
                        if let Some((board, created, capture)) = canvas_created {
                            let backend = self.loom_backend();
                            let queue = Arc::clone(&self.stage_embed_ui_queue);
                            let repaint = ctx.clone();
                            let target_pane = target.pane_id().to_owned();
                            let in_flight_lease = in_flight_lease
                                .take()
                                .expect("prepared Stage embed owns its in-flight lease");
                            launch_runtime.spawn(async move {
                                let result = handshake_backend_canvas::stage::take_back(&backend, &board, &created, &capture).await;
                                let mut queue =
                                    queue.lock().unwrap_or_else(|error| error.into_inner());
                                queue.push(StageEmbedUiCompletion::Compensation {
                                    _in_flight_lease: in_flight_lease,
                                    target_pane,
                                    result,
                                });
                                drop(queue);
                                repaint.request_repaint();
                            });
                            continue;
                        }
                        if let Ok(mut pane) = self.stage_pane.lock() {
                            pane.last_embed_back =
                                Some(crate::stage_pane::EmbedBackOutcome::TargetGone {
                                    pane_id: target.pane_id().to_owned(),
                                });
                        }
                        continue;
                    }

                    let event_provenance = fetch_result.as_ref().ok().map(|artifact| {
                        (
                            artifact.artifact_id.clone(),
                            artifact.sha256.clone(),
                            artifact.manifest.manifest_ref.clone(),
                        )
                    });
                    let outcome = match fetch_result {
                        Err(crate::interop::StageInteropError::EmbedBackEndpointAbsent {
                            probed_path,
                        }) => crate::stage_pane::EmbedBackOutcome::EndpointAbsent { probed_path },
                        Err(crate::interop::StageInteropError::ProvenanceMissing) => {
                            crate::stage_pane::EmbedBackOutcome::ProvenanceMissing
                        }
                        Err(error) => {
                            crate::stage_pane::EmbedBackOutcome::Failed(error.to_string())
                        }
                        Ok(artifact) => {
                            match crate::interop::embed_artifact_as_nodeview(&artifact) {
                                Err(crate::interop::StageInteropError::ProvenanceMissing) => {
                                    crate::stage_pane::EmbedBackOutcome::ProvenanceMissing
                                }
                                Err(error) => {
                                    crate::stage_pane::EmbedBackOutcome::Failed(error.to_string())
                                }
                                Ok(view) => {
                                    match &target {
                                        crate::stage_pane::EmbedTarget::Note {
                                            pane_id,
                                            document_id,
                                        } => {
                                            // Mutate the retained split pane at its own caret, then publish the
                                            // exact doc/undo result into the stable canonical save authority.
                                            // No temporary authority promotion can be undone by next-frame
                                            // prepare_visible_views while persistence is in flight.
                                            let result = (|| {
                                                let emitter = event_emitter.clone().ok_or_else(|| {
                                            "Stage embed target has no bound EventLedger emitter".to_owned()
                                        })?;
                                                let receipt = match causal_action_id.as_deref() {
                                            Some(id) => crate::event_emitter::NativeEditorEvent::stage_embed_back_correlated(
                                                view.provenance.artifact_id.clone(), pane_id.clone(), view.provenance.sha256.clone(),
                                                view.provenance.manifest_ref.clone(), id,
                                                crate::event_emitter::native_editor_actor_id(pane_id), workspace_id.clone(),
                                            ),
                                            None => crate::event_emitter::NativeEditorEvent::stage_embed_back(
                                                view.provenance.artifact_id.clone(), pane_id.clone(), view.provenance.sha256.clone(),
                                                view.provenance.manifest_ref.clone(),
                                                crate::event_emitter::native_editor_actor_id(pane_id), workspace_id.clone(),
                                            ),
                                        };
                                                let pending = crate::rich_editor::renderer::rich_editor_widget::PendingStageEmbedSave {
                                            link: view.node,
                                            artifact_id: view.provenance.artifact_id.clone(),
                                            sha256: view.provenance.sha256.clone(),
                                            target_pane: pane_id.clone(),
                                            workspace_id: workspace_id.clone(),
                                            target_epoch,
                                            emitter,
                                            receipt,
                                            in_flight_lease: in_flight_lease.take(),
                                            launch_runtime: Some(launch_runtime.clone()),
                                        };
                                                self.editor_mounts.rich_documents.insert_stage_embed_at_view_and_request_canonical_save(
                                            document_id,
                                            pane_id,
                                            pending,
                                        )
                                            })(
                                            );
                                            match result {
                                        Ok(()) => crate::stage_pane::EmbedBackOutcome::Persisting {
                                            artifact_id: view.provenance.artifact_id,
                                            sha256: view.provenance.sha256,
                                            target_pane: pane_id.clone(),
                                        },
                                        Err(error) if error.contains("another Stage embed") || error.contains("save in flight") => crate::stage_pane::EmbedBackOutcome::Busy,
                                        Err(error) => crate::stage_pane::EmbedBackOutcome::Failed(error),
                                    }
                                        }
                                        crate::stage_pane::EmbedTarget::Canvas {
                                            pane_id, ..
                                        } => {
                                            if canvas_inserted {
                                                crate::stage_pane::EmbedBackOutcome::Embedded {
                                                    artifact_id: view.provenance.artifact_id,
                                                    sha256: view.provenance.sha256,
                                                    target_pane: pane_id.clone(),
                                                }
                                            } else {
                                                crate::stage_pane::EmbedBackOutcome::Failed(
                                            "Stage capture fetched but Canvas insertion was not reconciled"
                                                .to_owned(),
                                        )
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    };
                    if matches!(
                        outcome,
                        crate::stage_pane::EmbedBackOutcome::Embedded { .. }
                    ) {
                        if let Some((artifact_id, sha256, manifest_ref)) = event_provenance {
                            let target_pane = target.pane_id().to_owned();
                            let event = match causal_action_id {
                                Some(id) => crate::event_emitter::NativeEditorEvent::stage_embed_back_correlated(
                                    artifact_id, target_pane.clone(), sha256, manifest_ref, id,
                                    crate::event_emitter::native_editor_actor_id(&target_pane), workspace_id,
                                ),
                                None => crate::event_emitter::NativeEditorEvent::stage_embed_back(
                                    artifact_id, target_pane.clone(), sha256, manifest_ref,
                                    crate::event_emitter::native_editor_actor_id(&target_pane), workspace_id,
                                ),
                            };
                            crate::event_emitter::dispatch_event_from_frame(ctx, event);
                        }
                        if let Ok(mut queue) = self.editor_mounts.secondary.canvas.events.lock() {
                            queue.push(crate::graph::canvas_board::CanvasEvent::Retry);
                        }
                    }
                    if let Ok(mut pane) = self.stage_pane.lock() {
                        pane.last_embed_back = Some(outcome);
                    }
                    ctx.request_repaint();
                }
            }
        }
    }

    fn drive_secondary_mounts(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        self.invalidate_stale_stage_embed_target();
        self.drain_stage_embed_ui_completions(ctx);

        // Save completion authority is shell-owned, not render-owned: drive and drain every rich state,
        // including hidden tabs. Locks are released before awaiting EventLedger persistence.
        let mut stage_embed_completions = Vec::new();
        for rich_state in self.editor_mounts.rich_documents.states() {
            if let Ok(mut state) = rich_state.lock() {
                crate::rich_editor::renderer::rich_editor_widget::RichEditorWidget::drive_save_and_draft(
                    ctx,
                    &mut state,
                );
                if let Some(completion) = state.take_stage_embed_save_completion() {
                    stage_embed_completions.push(completion);
                }
            }
        }
        self.take_note_block_saves(ctx);
        for completion in stage_embed_completions {
            match completion {
                crate::rich_editor::renderer::rich_editor_widget::StageEmbedSaveCompletion::Persisted(
                    pending,
                ) => {
                    let runtime = pending
                        .launch_runtime
                        .clone()
                        .or_else(|| self.runtime_handle.clone());
                    let ledger_pending = PendingStageLedgerEmission {
                        _in_flight_lease: pending.in_flight_lease,
                        emitter: pending.emitter,
                        receipt: pending.receipt,
                        artifact_id: pending.artifact_id,
                        sha256: pending.sha256,
                        target_pane: pending.target_pane,
                        workspace_id: pending.workspace_id,
                        target_epoch: pending.target_epoch,
                        last_error: None,
                    };
                    if let Some(runtime) = runtime {
                        spawn_stage_ledger_emit(
                            runtime,
                            Arc::clone(&self.stage_embed_ui_queue),
                            ctx.clone(),
                            ledger_pending,
                        );
                    } else {
                        let mut queue = self
                            .stage_embed_ui_queue
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        queue.push(StageEmbedUiCompletion::Ledger {
                            pending: ledger_pending,
                            result: Err(crate::event_emitter::EmitError::NoRuntime(
                                "stage_embed_back".to_owned(),
                            )),
                        });
                        drop(queue);
                        ctx.request_repaint();
                    }
                }
                crate::rich_editor::renderer::rich_editor_widget::StageEmbedSaveCompletion::Failed(
                    error,
                ) => {
                    if let Ok(mut pane) = self.stage_pane.lock() {
                        pane.last_embed_back =
                            Some(crate::stage_pane::EmbedBackOutcome::Failed(error));
                    }
                }
            }
        }

        // Capture the authoritative editor context on every frame, not only after Relevant Memory is
        // opened. The operator route opens that pane as a tab in the active pane; by then the editor tab
        // is no longer active, so this retained snapshot is the only truthful document/cursor/selection
        // context and also the provenance source for a subsequent proposal command.
        let memory_workspace_id = self
            .left_rail
            .project_tree
            .workspace_id()
            .map(ToOwned::to_owned)
            .or_else(|| {
                (!self.active_project_id.is_empty()).then(|| self.active_project_id.clone())
            })
            .unwrap_or_default();
        let interaction_bus = crate::interop::InteractionBus::get_or_init(ctx);
        let shared_selection =
            crate::interop::InteractionBus::with_try_lock(&interaction_bus, |bus| {
                bus.shared_selection().clone()
            })
            .unwrap_or(crate::interop::SharedSelection::None);
        let memory_context = self.active_memory_context(&memory_workspace_id, &shared_selection);

        // Drain every queue up-front into owned locals so the per-event routing can take `&mut self`
        // (the queues live behind `Arc<Mutex<_>>`, so the drain holds no borrow of `self`).
        let canvas_events: Vec<crate::graph::canvas_board::CanvasEvent> = self
            .editor_mounts
            .secondary
            .canvas.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let graph_events: Vec<crate::graph::graph_view::GraphEvent> = self
            .editor_mounts
            .secondary
            .graph.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let out_nav: Vec<crate::rich_editor::wikilinks::outgoing_links_panel::NavTarget> = self
            .editor_mounts
            .secondary
            .outgoing_nav
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let mem_nav: Vec<crate::fems::relevant_memory_panel::MemoryNavTarget> = self
            .editor_mounts
            .secondary
            .relevant_memory_nav
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let journal_events: Vec<crate::graph::daily_journal_panel::DailyJournalEvent> = self
            .editor_mounts
            .secondary
            .calendar.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        let stage_embed = self
            .editor_mounts
            .secondary
            .stage_embed_requested
            .swap(false, std::sync::atomic::Ordering::Relaxed);

        // 1. Canvas events -> real PATCH/POST via the MT-026 CanvasBoardClient (live round-trip gated).
        if !canvas_events.is_empty() {
            self.route_canvas_events(canvas_events, ctx);
        }

        // 2. Graph events -> depth re-query + node open.
        if !graph_events.is_empty() {
            self.route_graph_events(graph_events, ctx);
        }

        // 3. Outgoing-links nav targets -> MT-030 nav bus.
        for target in out_nav {
            use crate::rich_editor::wikilinks::outgoing_links_panel::NavTarget;
            let outcome = match target {
                NavTarget::Block { id } => {
                    crate::quick_switcher::ShellNavigator::open_loom_block(self, &id)
                }
                NavTarget::Unresolved { value } => {
                    // The link is never dropped: an unresolved target opens as a Loom block reference so
                    // the shell surfaces a status (the create/resolve path is the editor's own).
                    crate::quick_switcher::ShellNavigator::open_loom_block(self, &value)
                }
            };
            self.surface_nav_outcome(&outcome);
            ctx.request_repaint();
        }

        // 4. Relevant-memory nav -> MT-030 nav bus.
        for target in mem_nav {
            use crate::fems::relevant_memory_panel::MemoryNavTarget;
            let outcome = match target {
                MemoryNavTarget::Document { document_id, .. } => {
                    crate::quick_switcher::ShellNavigator::open_document(self, &document_id)
                }
                MemoryNavTarget::Uri { uri } => {
                    let block_id = uri.strip_prefix("loom://block/").unwrap_or(uri.as_str());
                    crate::quick_switcher::ShellNavigator::open_loom_block(self, block_id)
                }
                MemoryNavTarget::Event { event_id } => {
                    crate::quick_switcher::ShellNavigator::open_loom_block(self, &event_id)
                }
            };
            self.surface_nav_outcome(&outcome);
            ctx.request_repaint();
        }

        // 5. Daily-journal date selection -> open-or-create the daily note.
        for event in journal_events {
            use crate::graph::daily_journal_panel::DailyJournalEvent;
            match event {
                DailyJournalEvent::DateNavigated(date) => {
                    self.show_journal_day(date);
                    // The journal tabs take the new day first, so that no other one is opened for it.
                    self.name_journal_tabs();
                    if !self.is_shown(&PaneType::LoomDailyJournal) {
                        self.open_content_on_active_pane(
                            PaneType::LoomDailyJournal,
                            Some(calendar::journal_content_id(date)),
                        );
                        self.name_journal_tabs();
                    }
                    ctx.request_repaint();
                }
                DailyJournalEvent::FocusCalendarEvent(event_id) => {
                    let bus = crate::interop::InteractionBus::get_or_init(ctx);
                    let route = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                        bus.register_focus_calendar_event_command();
                        if bus.focus_calendar_event(ctx, event_id.clone()) {
                            bus.take_pending_calendar_event_focus()
                        } else {
                            None
                        }
                    });
                    match route.flatten() {
                        Some(event_id) => {
                            self.open_content_on_active_pane(
                                PaneType::CalendarEvent,
                                Some(event_id),
                            );
                            ctx.request_repaint();
                        }
                        None => {
                            // A contended shared bus must not drop the clicked event. Requeue the exact
                            // payload for the next frame; command registration makes dispatch failure
                            // transient too, and the one-shot bus slot prevents stale reuse.
                            if let Ok(mut queue) =
                                self.editor_mounts.secondary.calendar.events.lock()
                            {
                                queue.push(DailyJournalEvent::FocusCalendarEvent(event_id));
                            }
                            ctx.request_repaint();
                        }
                    }
                }
                DailyJournalEvent::OpenDocument(doc_id) => {
                    let outcome =
                        crate::quick_switcher::ShellNavigator::open_document(self, doc_id.as_str());
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                DailyJournalEvent::None => {}
            }
        }

        // WP-KERNEL-012 MT-066 REMEDIATION (operator reopen item 4 — the embed-back leg is LIVE):
        // when "Embed Stage Capture" fired (the palette command arm OR the in-pane "Capture -> Embed back"
        // button both set `stage_embed_requested`), actually RUN the embed-back read off the tokio runtime
        // handle and feed the typed outcome onto the SHARED Stage pane, mirroring the relevant-memory
        // off-thread FEMS read below. The main-thread inputs (embed target, probe id, live-pane snapshot)
        // are resolved first, then moved into the off-thread task. The Stage embed-back HTTP route is
        // resolved through the live Stage artifact read. A successful fetch is inserted into the active
        // rich document with persisted provenance before success is recorded/emitted; any transport,
        // endpoint, stale-target, or insertion failure remains an honest typed outcome. An in-flight guard
        // prevents a repeated press from stacking probes.
        if stage_embed {
            if let Some(mut pending) = self.stage_embed_ledger_retry.take() {
                if self.active_project_id != pending.workspace_id {
                    let workspace_id = pending.workspace_id.clone();
                    let outcome = stage_ledger_pending_outcome(
                        &pending,
                        format!(
                            "receipt belongs to workspace '{workspace_id}'; switch back before retrying"
                        ),
                    );
                    self.stage_embed_ledger_retry = Some(pending);
                    if let Ok(mut pane) = self.stage_pane.lock() {
                        pane.last_embed_back = Some(outcome);
                    }
                } else if rebind_stage_ledger_emitter_from_bus(ctx, &mut pending) {
                    // WorkerClosed/NoRuntime/WorkspaceMismatch belong to the old emitter generation.
                    // Rebind the exact immutable receipt to the current emitter for its own workspace.
                    let Some(runtime) = self.runtime_handle.clone() else {
                        let outcome = stage_ledger_pending_outcome(
                            &pending,
                            "live same-workspace emitter exists but the async runtime is unavailable",
                        );
                        self.stage_embed_ledger_retry = Some(pending);
                        if let Ok(mut pane) = self.stage_pane.lock() {
                            pane.last_embed_back = Some(outcome);
                        }
                        ctx.request_repaint();
                        return;
                    };
                    spawn_stage_ledger_emit(
                        runtime,
                        Arc::clone(&self.stage_embed_ui_queue),
                        ctx.clone(),
                        pending,
                    );
                } else {
                    let outcome = stage_ledger_pending_outcome(
                        &pending,
                        "no live same-workspace EventLedger emitter is bound; retry after runtime rebind",
                    );
                    self.stage_embed_ledger_retry = Some(pending);
                    if let Ok(mut pane) = self.stage_pane.lock() {
                        pane.last_embed_back = Some(outcome);
                    }
                }
                ctx.request_repaint();
            } else if let Some(rt) = self.runtime_handle.clone() {
                if !self
                    .stage_embed_back_in_flight
                    .swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    let target = self.stage_embed_back_inputs();
                    let Some(target) = target else {
                        self.stage_embed_back_in_flight
                            .store(false, std::sync::atomic::Ordering::Release);
                        if let Ok(mut pane) = self.stage_pane.lock() {
                            pane.last_embed_back = Some(
                                crate::stage_pane::EmbedBackOutcome::Failed(
                                    "Stage embed-back requires a live retained note or Canvas target"
                                        .to_owned(),
                                ),
                            );
                        }
                        ctx.request_repaint();
                        return;
                    };
                    let target_epoch = self
                        .stage_embed_target_epoch
                        .load(std::sync::atomic::Ordering::Acquire);
                    let workspace = self.active_project_id.clone();
                    let base_url = self.stage_embed_back_base_url.clone();
                    let stage = Arc::clone(&self.stage_pane);
                    let capture_request = stage.lock().ok().and_then(|pane| {
                        pane.causal_action_id.as_deref().map(|causal_action_id| {
                            crate::interop::StageCaptureRequest::from_routed_content(
                                &pane.content,
                                causal_action_id,
                            )
                        })
                    });
                    let stage_causal_action_id = capture_request
                        .as_ref()
                        .and_then(|request| request.as_ref().ok())
                        .map(|request| request.correlation_id.clone());
                    let stage_event_emitter = {
                        let bus = crate::interop::InteractionBus::get_or_init(ctx);
                        crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                            bus.event_emitter().cloned()
                        })
                        .flatten()
                    };
                    let account = self.local_account.context().cloned();
                    let backend = self.loom_backend();
                    let in_flight = Arc::clone(&self.stage_embed_back_in_flight);
                    let completion_queue = Arc::clone(&self.stage_embed_ui_queue);
                    let repaint = ctx.clone();
                    let launch_runtime = rt.clone();
                    rt.spawn(async move {
                        let in_flight_lease =
                            crate::stage_pane::StageEmbedInFlightLease::new(in_flight);
                        let client = match base_url {
                            Some(url) => crate::interop::StageClient::with_base_url(url),
                            None => crate::interop::StageClient::production(),
                        }
                        .with_authenticated_context(account);
                        let mut fetch_result = match capture_request {
                            Some(Ok(request)) => match client
                                .create_stage_capture(&workspace, &request)
                                .await
                            {
                                Ok(created) => {
                                    client
                                        .fetch_stage_artifact(&workspace, &created.artifact_id)
                                        .await
                                }
                                Err(error) => Err(error),
                            },
                            Some(Err(error)) => Err(error),
                            None => Err(crate::interop::StageInteropError::BadSelection(
                                "Stage capture requires routed content with a causal action id"
                                    .to_owned(),
                            )),
                        };
                        let mut canvas_inserted = false;
                        let mut canvas_created_by_this_request = None;
                        if let (Ok(artifact), crate::stage_pane::EmbedTarget::Canvas { canvas_id, .. }) =
                            (&fetch_result, &target)
                        {
                            let board = Board { workspace: workspace.clone(), canvas: canvas_id.clone() };
                            let capture = Capture::new(
                                artifact.artifact_id.clone(),
                                artifact.sha256.clone(),
                                artifact.manifest.manifest_ref.clone(),
                                artifact.correlation_id.clone(),
                            );
                            let frame = Frame {
                                x: 40.0,
                                y: 40.0,
                                w: crate::graph::canvas_board::DEFAULT_CARD_W,
                                h: crate::graph::canvas_board::DEFAULT_CARD_H,
                            };
                            match handshake_backend_canvas::stage::ensure_card(&backend, &board, &capture, frame).await {
                                Ok(created) => {
                                    canvas_inserted = true;
                                    if created.by_request {
                                        canvas_created_by_this_request = Some((board, created, capture));
                                    }
                                }
                                Err(error) => {
                                    fetch_result = Err(crate::interop::StageInteropError::Transport(format!(
                                        "Stage capture stored but Canvas insertion/reconciliation failed: {error}"
                                    )));
                                }
                            }
                        }
                        let mut queue = completion_queue
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        queue.push(StageEmbedUiCompletion::Prepared(PreparedStageEmbed {
                            in_flight_lease,
                            launch_runtime,
                            target,
                            target_epoch,
                            workspace_id: workspace,
                            causal_action_id: stage_causal_action_id,
                            fetch_result,
                            canvas_inserted,
                            canvas_created: canvas_created_by_this_request,
                            event_emitter: stage_event_emitter,
                        }));
                        drop(queue);
                        repaint.request_repaint();
                    });
                } else if let Ok(mut pane) = self.stage_pane.lock() {
                    pane.last_embed_back = Some(crate::stage_pane::EmbedBackOutcome::Busy);
                }
            } else if let Ok(mut pane) = self.stage_pane.lock() {
                pane.last_embed_back =
                    Some(crate::stage_pane::EmbedBackOutcome::RuntimeUnavailable);
            }
            ctx.request_repaint();
        }

        // 6. Relevant-memory refresh-for-context (AC-080-5 / MT-063). Once the operator/agent opens the
        // mounted pane, subscribe its debounced refresh to the active workspace context. The rendered
        // stable Refresh control can force a new read for the same context; both paths use the app-bound
        // backend URL and run off-thread. The FEMS read route EXISTS (WP-009
        // MT-109 shipped `GET /workspaces/{ws}/memory/pack`, bound in `api::memory::routes`); the live
        // /memory/pack round-trip is NEEDS_MANAGED_RESOURCE_PROOF (it needs a running backend + its
        // embedded SurrealDB store).
        // In a harness with no backend the fetch resolves to a typed blocker (a Transport error, or the
        // `EndpointMissing` 404 variant) and the panel renders its empty-state banner — an HONEST typed
        // blocker, never a faked pack. `refresh_for_context` is the sole automatic debounce, so switching
        // A -> B -> A fetches each active workspace without a stale app-wide one-shot flag.
        if !self.capturing_snapshot {
            let relevant_memory_type = PaneType::Placeholder(
                crate::editor_pane_factories::RELEVANT_MEMORY_PANE_LABEL.to_owned(),
            );
            if !memory_workspace_id.is_empty()
                && self.any_tab_of_type(&relevant_memory_type)
                && self.runtime_handle.is_some()
            {
                let rt = self.runtime_handle.clone().expect("runtime checked above");
                let mem_ctx = memory_context;
                let refresh_generation = self
                    .editor_mounts
                    .secondary
                    .relevant_memory
                    .lock()
                    .map(|mut p| {
                        let should_fetch = if p.take_refresh_request() {
                            p.force_refresh_for_context(mem_ctx.clone());
                            true
                        } else {
                            p.refresh_for_context(mem_ctx.clone())
                        };
                        should_fetch.then(|| p.refresh_generation())
                    })
                    .unwrap_or(None);
                if let Some(refresh_generation) = refresh_generation {
                    let panel = Arc::clone(&self.editor_mounts.secondary.relevant_memory);
                    let workspace = memory_workspace_id;
                    let backend_base = self.rich_doc_base_url.clone();
                    let account = self.local_account.context().cloned();
                    let repaint = ctx.clone();
                    rt.spawn(async move {
                        let client = crate::fems::memory_client::MemoryClient::with_client(
                            handshake_backend_connection::shared_client(),
                            backend_base,
                        )
                        .with_authenticated_context(account);
                        let result = client.fetch_pack(&workspace, &mem_ctx).await;
                        if let Ok(mut p) = panel.lock() {
                            match result {
                                Ok(pack) => {
                                    p.set_pack_for_generation(refresh_generation, pack);
                                }
                                Err(err) => {
                                    p.set_blocker_for_generation(refresh_generation, err);
                                }
                            }
                        }
                        repaint.request_repaint();
                    });
                }
            }
        }

        // ── WP-KERNEL-012 E11 remediation wave: drive the newly mounted side panes ───────────────────
        self.drive_remediation_mounts(ctx);
    }

    /// True when any pane's tab strip currently hosts a tab of `pane_type` (the cheap visibility signal
    /// the remediation-wave initial fetches key on, so a pane the operator never opened costs no HTTP).
    fn any_tab_of_type(&self, pane_type: &PaneType) -> bool {
        self.tab_bar_states
            .values()
            .any(|bar| bar.tabs.iter().any(|tab| &tab.pane_type == pane_type))
    }

    /// Whether a pane shows this page now, not only holds it in a tab behind another.
    fn is_shown(&self, pane_type: &PaneType) -> bool {
        self.tab_bar_states
            .values()
            .any(|bar| bar.active().is_some_and(|tab| &tab.pane_type == pane_type))
    }

    /// WP-KERNEL-012 E11 remediation wave (lane W1): the per-frame drive for the previously ORPHANED
    /// side panes — tags (MT-023), sidebar (MT-024), folders (MT-022), wiki page (MT-025/059), block
    /// collections (MT-027), flight recorder (MT-036), journal editing + calendar interop (MT-019/067).
    /// Same discipline as the other drives: initial fetch on first visibility, non-blocking cell polls,
    /// event queues drained + routed through the EXISTING verified clients, skipped during a
    /// snapshot-capture pass.
    fn drive_remediation_mounts(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        let workspace = if self.active_project_id.is_empty() {
            DEFAULT_PROJECT_ID.to_owned()
        } else {
            self.active_project_id.clone()
        };

        self.drive_tags(ctx, &workspace);
        self.drive_sidebar(ctx, &workspace);
        self.drive_folders(ctx, &workspace);
        self.drive_wiki(ctx, &workspace);
        self.drive_collection(ctx, &workspace);
        self.drive_flight_recorder_pane(ctx);
        self.drive_journal_and_calendar(ctx, &workspace);
        self.name_journal_tabs();
    }

    /// MT-036 REMEDIATION: fire ONE real `GET /flight_recorder` when the mounted pane first renders,
    /// and resolve the pane's load state when the fetch cell delivers (no perpetual spinner).
    fn drive_flight_recorder_pane(&mut self, ctx: &egui::Context) {
        use std::sync::atomic::Ordering;
        let sec = &self.editor_mounts.secondary;
        if sec.fr_load_requested.load(Ordering::Relaxed)
            && !sec.fr_fetch_started.swap(true, Ordering::Relaxed)
        {
            // Consume the request only after this frame successfully claims an idle fetch slot. A
            // refresh clicked during an active GET remains queued and starts on the frame after the
            // current delivery completes.
            sec.fr_load_requested.store(false, Ordering::Relaxed);
            sec.fr_delivered.store(false, Ordering::Relaxed);
            let workspace = self.active_project_id.clone();
            let generation = sec.fr_fetch.begin(workspace.clone());
            if let Ok(mut pane) = sec.fr_pane.lock() {
                pane.begin_loading(generation);
            }
            match self.runtime_handle.clone() {
                Some(rt) => {
                    let url = format!("{}/api/flight_recorder", self.rich_doc_base_url);
                    let client = handshake_backend_connection::shared_client();
                    let cell = sec.fr_fetch.clone();
                    let repaint = ctx.clone();
                    let account = self.local_account.context().cloned();
                    rt.spawn(async move {
                        let result = async {
                            // MT-111 / AC-111-4: the recorder read is capability-gated by MT-109. An
                            // OMITTED OR BLANK `wsid` escalates to `fr.read.global`, which is granted
                            // to NO profile and therefore always 403s, so a blank active workspace is
                            // a typed local failure instead of a request that can never succeed.
                            if workspace.trim().is_empty() {
                                return Err(
                                    "no active workspace bound: a scoped GET /api/flight_recorder?wsid= \
                                     cannot be issued (an unscoped read requires fr.read.global, which \
                                     is granted to no profile)"
                                        .to_owned(),
                                );
                            }
                            // MT-111 / AC-111-2: present the same live native-MCP binding credential
                            // the ingestion path presents. Fail-closed and typed when it is absent —
                            // never an unauthenticated read that silently renders an empty pane.
                            let account = account.ok_or_else(|| "Account login required".to_owned())?;
                            // Workspace is the security/ownership boundary. Do not pre-filter to the
                            // native-editor `system` actor here: the mounted pane also renders the
                            // canonical FEMS lifecycle families (FR-EVT-MEM-001..005), whose event
                            // types and actors intentionally differ. The closed parser below remains
                            // the trust boundary for which workspace rows become visible.
                            let request = account.authorize(client.get(&url).query(&[("wsid", workspace.as_str())]))?;
                            let resp = client.execute(request).await
                                .map_err(|e| e.to_string())?;
                            account.observe_status(resp.status());
                            if !resp.status().is_success() {
                                return Err(format!("GET /flight_recorder -> {}", resp.status()));
                            }
                            let body: serde_json::Value =
                                resp.json().await.map_err(|e| e.to_string())?;
                            if !account.is_active() { return Err("Account session is no longer active".into()); }
                            crate::editor_pane_factories::flight_recorder_rows_from_json(&body)
                        }
                        .await;
                        if cell.deliver_if_current(generation, workspace, result) {
                            repaint.request_repaint();
                        }
                    });
                }
                None => {
                    // Headless: a typed failure, never a hang.
                    sec.fr_fetch.deliver_if_current(
                        generation,
                        workspace,
                        Err(
                            "no runtime bound (headless shell): flight recorder fetch unavailable"
                                .to_owned(),
                        ),
                    );
                }
            }
        }
        if sec.fr_fetch.is_resolved()
            && !sec
                .fr_delivered
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            if let Ok(mut pane) = sec.fr_pane.lock() {
                pane.load_now();
            }
            sec.fr_fetch_started.store(false, Ordering::Relaxed);
            ctx.request_repaint();
        }
    }

    /// MT-068: resolve the exact clicked WP/MT reference and run its reverse lookup against the live
    /// backend. Flight Recorder events are emitted only after the corresponding production read succeeds;
    /// a navigation click never fabricates a resolution or reverse-lookup result.
    fn emit_locus_interop_events(
        &self,
        ctx: &egui::Context,
        locus: crate::interop::locus_interop::LocusRef,
    ) {
        let Some(rt) = self.runtime_handle.clone() else {
            return;
        };
        let workspace = self.active_project_id.clone();
        if workspace.trim().is_empty() {
            return;
        }
        let base_url = self.rich_doc_base_url.clone();
        let reverse_lookup = Arc::new(
            crate::interop::cross_ref::FindNotesHttp::new(base_url.clone())
                .with_authenticated_context(self.local_account.context().cloned()),
        );
        // MT-154: the Locus record read carries the same account session as the reverse lookup.
        let service = crate::interop::locus_interop::LocusInteropService::with_base_url(
            base_url,
            workspace.clone(),
            reverse_lookup,
        )
        .with_authenticated_context(self.local_account.context().cloned());
        let repaint = ctx.clone();
        rt.spawn(async move {
            let record = match service.resolve_locus_ref(&locus).await {
                Ok(record) => record,
                Err(error) => {
                    tracing::warn!(locus = %locus.to_uri(), ?error, "locus resolution failed");
                    repaint.request_repaint();
                    return;
                }
            };
            let pane_id = "pane-rich";
            let target_kind = match record.kind {
                crate::interop::locus_interop::LocusRefKind::WorkPacket => "work_packet",
                crate::interop::locus_interop::LocusRefKind::Microtask => "microtask",
            };
            let resolved = crate::event_emitter::NativeEditorEvent::locus_ref_resolved(
                locus.to_uri(),
                target_kind,
                record.id,
                pane_id,
                crate::event_emitter::native_editor_actor_id(pane_id),
                workspace.clone(),
            );
            crate::event_emitter::dispatch_event_from_frame(&repaint, resolved);

            match service.find_documents_referencing(&locus).await {
                Ok(documents) => {
                    let mut document_ids = documents
                        .into_iter()
                        .map(|document| document.document_id)
                        .collect::<Vec<_>>();
                    document_ids.sort();
                    document_ids.dedup();
                    if !document_ids.is_empty() {
                        let reverse = crate::event_emitter::NativeEditorEvent::locus_reverse_lookup(
                            locus.to_uri(),
                            document_ids,
                            pane_id,
                            crate::event_emitter::native_editor_actor_id(pane_id),
                            workspace,
                        );
                        crate::event_emitter::dispatch_event_from_frame(&repaint, reverse);
                    }
                }
                Err(error) => {
                    tracing::warn!(locus = %locus.to_uri(), ?error, "locus reverse lookup failed");
                }
            }
            repaint.request_repaint();
        });
    }

    fn drive_graph_and_canvas_feeds(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        let workspace = if self.active_project_id.is_empty() {
            DEFAULT_PROJECT_ID.to_owned()
        } else {
            self.active_project_id.clone()
        };

        self.drive_graph(ctx, &workspace);
        self.drive_canvas(ctx, &workspace);

        // ── Outgoing links (MT-062): re-bucket the load-path links when the resolver index grows ─────
        if !self.outgoing_links_raw.is_empty() {
            let rich_state = self.active_rich_state();
            let watermark = rich_state
                .lock()
                .ok()
                .map(|s| {
                    (
                        s.wikilinks.resolver_index.title_count(),
                        s.wikilinks.resolver_index.alias_count(),
                    )
                })
                .unwrap_or((0, 0));
            if self.outgoing_links_index_watermark != Some(watermark) {
                let (resolved, unresolved) = {
                    let state = rich_state.lock().unwrap_or_else(|p| p.into_inner());
                    crate::rich_editor::wikilinks::outgoing_links_panel::bucket_links(
                        self.outgoing_links_raw.clone(),
                        &state.wikilinks.resolver_index,
                    )
                };
                if let Ok(mut panel) = self.editor_mounts.secondary.outgoing_links.lock() {
                    panel.resolved = resolved;
                    panel.unresolved = unresolved;
                    panel.loading = false;
                    panel.error = None;
                }
                self.outgoing_links_index_watermark = Some(watermark);
                ctx.request_repaint();
            }
        }
    }

    /// WP-KERNEL-012 MT-079: surface a `NavDispatchOutcome` from an editor-event route the same way the
    /// quick-switcher does — clear the nav-status segment on a successful `Opened`, or record the typed
    /// status (e.g. the editor-pane seam) so it is perceivable to the operator + a swarm agent. Reuses
    /// the existing `quick_switcher_nav_status` surface (no second status mechanism).
    fn surface_nav_outcome(&mut self, outcome: &crate::quick_switcher::NavDispatchOutcome) {
        match outcome {
            crate::quick_switcher::NavDispatchOutcome::Opened { .. } => {
                self.quick_switcher_nav_status = None;
            }
            other => {
                self.quick_switcher_nav_status = Some(other.status_text());
            }
        }
    }

    fn reconcile_stage_ledger_pending_ui(&self) {
        let Some(pending) = self.stage_embed_ledger_retry.as_ref() else {
            return;
        };
        if self.active_project_id != pending.workspace_id {
            return;
        }
        let error = pending
            .last_error
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "exact EventLedger acknowledgement remains pending".to_owned());
        let outcome = stage_ledger_pending_outcome(pending, error);
        if let Ok(mut stage) = self.stage_pane.lock() {
            stage.last_embed_back = Some(outcome);
        }
    }

    /// HBR-QUIET: no foreground window is popped; both surfaces are docked panels drawn inside the frame.
    fn drive_ckc_interop(&mut self, ctx: &egui::Context) {
        // A snapshot-capture pass must NOT consume the bus (the real frame owns the drain), or a routed
        // item would be lost to the throwaway capture context (the `drain_shell_events` guard pattern).
        if !self.capturing_snapshot {
            self.take_opened_code(ctx);
            let bus = crate::interop::InteractionBus::get_or_init(ctx);
            // The shell's active pane is the cross-surface focus authority. Publish it immediately
            // before shortcut dispatch so a stale Code/Rich widget owner cannot steal Canvas, Graph, or
            // Stage undo/redo. Settings/palette/switcher own their text-input shortcuts while open: the
            // shell must not consume Ctrl+Z/Y before those overlays render.
            let suppress_undo_shortcuts =
                self.settings_open || self.command_palette_open || self.quick_switcher.state.is_open();
            if !suppress_undo_shortcuts {
                if let Some(pane) = self.undo_target_pane(ctx) {
                    let cross_only = self.undo_target_is_cross_only(&pane);
                    let _ = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                        b.set_undo_focus_owner(pane, cross_only);
                    });
                }
                // MT-033/035: Ctrl/Cmd+Shift+Z is the shell-owned direct cross-pane undo chord. Consume
                // it before central panes render. The helper acquires the bus before consuming input, so
                // contention never swallows the operator's key event as a false success.
                if crate::interop::InteractionBus::dispatch_registered_shortcut_from_input(
                    ctx,
                    &bus,
                    crate::interop::CMD_UNDO_CROSS_PANE,
                ) == Some(true)
                {
                    ctx.request_repaint();
                }
                // Ctrl+Z/Ctrl+Y are local-first for the published active pane and fall back cross-pane.
                for command in [crate::interop::CMD_UNDO, crate::interop::CMD_REDO] {
                    if crate::interop::InteractionBus::dispatch_registered_shortcut_from_input(
                        ctx, &bus, command,
                    ) == Some(true)
                    {
                        ctx.request_repaint();
                    }
                }
            }
            // A route already visible in Stage keeps its exact receipt in a route-owned slot until the
            // bounded frame/EventLedger path accepts it. Retry before admitting or applying another route.
            let retained_stage_receipt = self
                .stage_pane
                .lock()
                .ok()
                .and_then(|pane| pane.pending_route_receipt());
            if let Some(receipt) = retained_stage_receipt {
                if !dispatch_or_retain_stage_route_receipt(
                    ctx,
                    &self.stage_pane,
                    &self.stage_embed_ui_queue,
                    self.runtime_handle.clone(),
                    receipt,
                ) {
                    ctx.request_repaint();
                }
            }
            // WP-KERNEL-012 MT-032/033/034/068 REMEDIATION: drain all pending interop seams each frame
            // (previously only the stage-content drain existed; the navigation / code-symbol / locus
            // seams were staged by real click paths but drained ONLY by tests — a live dead-end).
            let drained = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                (
                    bus.pending_stage_route().cloned(),
                    bus.take_pending_stage_error(),
                    bus.take_pending_navigation(),
                    bus.take_pending_code_symbol(),
                    bus.take_pending_locus_ref(),
                )
            });
            if let Some((stage_route, route_error, nav_doc, code_symbol, locus_ref)) = drained {
                let stage_route_attempted = stage_route.is_some() || route_error.is_some();
                if let Some(route) = stage_route {
                    let stage = Arc::clone(&self.stage_pane);
                    // Lock order is Stage -> bus. The Stage mutation, exact-event acknowledgement, and
                    // undo registration are one critical section. The immutable receipt is returned from
                    // that section and handed to the bounded frame retry bridge only after BOTH locks are
                    // released. The UI-completion bridge keeps the exact receipt through queue admission
                    // and clears it only after EventLedger persistence acknowledgement.
                    let committed_receipt = if let Ok(mut pane) = stage.try_lock() {
                        crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
                            let pending_matches =
                                bus.pending_stage_route().is_some_and(|pending| {
                                    pending.receipt.event_id == route.receipt.event_id
                                });
                            if !pending_matches {
                                return None;
                            }
                            if pane.has_pending_route_receipt() {
                                return None;
                            }

                            let previous = pane.route_snapshot();
                            pane.set_content_correlated(
                                route.content.clone(),
                                route.causal_action_id.clone(),
                            );
                            let next = pane.route_snapshot();
                            let acknowledged =
                                bus.ack_pending_stage_route(&route.receipt.event_id).expect(
                                    "exact pending Stage route was checked while bus lock was held",
                                );
                            crate::stage_pane::push_route_to_stage_undo(
                                bus,
                                &stage,
                                previous,
                                next,
                                format!("sending {} to Stage", route.content.notice_name()),
                            );
                            Some(acknowledged.receipt)
                        })
                        .flatten()
                    } else {
                        None
                    };
                    if let Some(receipt) = committed_receipt {
                        let causal_action_id = receipt
                            .payload
                            .get("causal_action_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("uncorrelated")
                            .to_owned();
                        if self
                            .observed.stage_action
                            .matches_route_success(&receipt.event_id, &causal_action_id)
                        {
                            let target = self
                                .observed.stage_action
                                .target()
                                .map(str::to_owned)
                                .expect("exact route completion retains its target");
                            let detail = serde_json::json!({
                                "route_receipt_event_id": receipt.event_id,
                                "flight_recorder_action": receipt.action.as_str(),
                                "causal_action_id": causal_action_id,
                                "actor_id": receipt.actor_id,
                                "workspace_id": receipt.workspace_id,
                                "content_kind": route.content_kind,
                                "content_summary": route.content.summary(),
                            })
                            .to_string();
                            self.observed.stage_action.applied_for(&target, detail);
                        }
                        dispatch_or_retain_stage_route_receipt(
                            ctx,
                            &stage,
                            &self.stage_embed_ui_queue,
                            self.runtime_handle.clone(),
                            receipt,
                        );
                    } else {
                        ctx.request_repaint();
                    }
                    self.open_stage_surface(ctx);
                }
                if let Some(error) = route_error {
                    if self.observed.stage_action.target()
                        == Some("command-palette.option.hs-stage-palette-route")
                        && self
                            .observed.stage_action
                            .matches_route_error(&error.request_id, &error.causal_action_id)
                    {
                        let target = "command-palette.option.hs-stage-palette-route";
                        self.observed.stage_action.failed_for(
                            target,
                            error.message.clone(),
                            serde_json::json!({
                                "typed_outcome": "route_unavailable",
                                "route_error_request_id": error.request_id,
                                "causal_action_id": error.causal_action_id,
                                "correlation_generation": self.observed.stage_action.generation(),
                                "stage_content": "empty",
                                "stage_visible_value": "(nothing routed to Stage)",
                            })
                            .to_string(),
                        );
                    }
                    if let Ok(mut stage) = self.stage_pane.lock() {
                        stage.set_route_error(error.message);
                    }
                    self.open_stage_surface(ctx);
                }
                if stage_route_attempted {
                    if let Some(pending) = self.stage_embed_ledger_retry.as_ref() {
                        let error = pending
                            .last_error
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| {
                                "exact EventLedger acknowledgement remains pending".to_owned()
                            });
                        let outcome = stage_ledger_pending_outcome(pending, error);
                        if let Ok(mut stage) = self.stage_pane.lock() {
                            stage.last_embed_back = Some(outcome);
                        }
                    }
                }
                // MT-032: a staged CMD_OPEN_DOCUMENT target (NoteRefs click / backlink row) opens the
                // document through the SAME ShellNavigator seam the quick switcher uses.
                if let Some(document_id) = nav_doc {
                    self.nav_pending_label = Some(document_id.clone());
                    let outcome =
                        crate::quick_switcher::ShellNavigator::open_document(self, &document_id);
                    self.nav_pending_label = None;
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                // MT-034: a staged CMD_OPEN_CODE_SYMBOL target (a clicked [[code:…]] chip) opens the
                // code editor at the symbol through ShellNavigator::open_code_symbol.
                if let Some(symbol_entity_id) = code_symbol {
                    self.nav_pending_label = Some(symbol_entity_id.clone());
                    let outcome = crate::quick_switcher::ShellNavigator::open_code_symbol(
                        self,
                        &symbol_entity_id,
                    );
                    self.nav_pending_label = None;
                    self.surface_nav_outcome(&outcome);
                    ctx.request_repaint();
                }
                // MT-068: a staged CMD_OPEN_LOCUS_REF target (a clicked locus chip, original-case
                // canonical `locus://{wp|mt}/{id}`) routes to the WP/MT navigator seams.
                if let Some(locus_uri) = locus_ref {
                    match crate::interop::locus_interop::parse_locus_ref(&locus_uri) {
                        Some(locus) => {
                            self.emit_locus_interop_events(ctx, locus.clone());
                            self.nav_pending_label = Some(locus.id.clone());
                            let outcome = match locus.kind {
                                crate::interop::locus_interop::LocusRefKind::WorkPacket => {
                                    crate::quick_switcher::ShellNavigator::open_work_packet(
                                        self, &locus.id,
                                    )
                                }
                                crate::interop::locus_interop::LocusRefKind::Microtask => {
                                    crate::quick_switcher::ShellNavigator::open_micro_task(
                                        self, &locus.id, None,
                                    )
                                }
                            };
                            self.nav_pending_label = None;
                            // MT-068 V5: record the EXACT navigation this drain performed so the durable
                            // Locus completion observer can terminalize against a real routed identity
                            // instead of the click merely having been consumed. Only a successful
                            // `Opened` outcome is recorded; a `NoTargetPane`/`Unsupported` outcome leaves
                            // the previous routed identity untouched and the observer times out into a
                            // TYPED rejection.
                            if matches!(
                                outcome,
                                crate::quick_switcher::NavDispatchOutcome::Opened { .. }
                            ) {
                                self.observed.routed_locus =
                                    Some(routed_locus_ref(&locus));
                            }
                            self.surface_nav_outcome(&outcome);
                        }
                        None => {
                            // Unparseable ref: never a silent drop — surface the typed status.
                            tracing::warn!("locus drain: unparseable locus ref '{locus_uri}'");
                            self.quick_switcher_nav_status =
                                Some(format!("Unrecognized locus reference: {locus_uri}"));
                        }
                    }
                    ctx.request_repaint();
                }
            }
            // Route undo/redo restores route-owned snapshot state only. Reconcile LedgerPending from
            // the shell's exact retained receipt in the same frame so the action never masquerades as
            // a new capture after history navigation.
            self.reconcile_stage_ledger_pending_ui();
        }

        let palette = self.current_theme.palette();

        // ── Right edge: the Atelier/CKC drag-source side panel (mirrors the left activity rail) ─────────
        // CastKit and Ingest embed this panel themselves; its queued actions are drained either way.
        let show_side_panel = self.atelier_panel_open
            && !matches!(self.module_switcher.active(), ModuleId::Ckc | ModuleId::Ingest);
        {
            let mut actions = Vec::new();
            let panel_palette = palette.clone();
            {
                let mut panel = self.atelier_side_panel.lock().unwrap_or_else(|p| p.into_inner());
                if show_side_panel {
                    let host = "atelier-side-panel-host";
                    let shown = egui::SidePanel::right(host)
                        .resizable(true)
                        .min_width(200.0)
                        .default_width(crate::person_view::panel_width(ctx, host, 260.0))
                        .show(ctx, |ui| {
                            panel.show(ui, &panel_palette);
                        });
                    crate::person_view::keep_panel_width(ctx, host, shown.response.rect.width(), 260.0);
                }
                while let Some(action) = panel.take_action() {
                    actions.push(action);
                }
            }
            for action in actions {
                match action {
                    crate::atelier_side_panel::AtelierPanelAction::InsertIntoActiveEditor(
                        atelier_ref,
                    ) => {
                        let target =
                            crate::atelier_side_panel::item_author_id(&atelier_ref.item_id);
                        let attributed =
                            self.dispatched_target().as_deref() == Some(target.as_str());
                        if attributed {
                            let semantic = self.stage_item_semantic(&target);
                            self.observed.stage_action.begin(Instant::now(), &target, semantic);
                        }
                        let link = crate::interop::DragPayload::AtelierRef(atelier_ref)
                            .to_hs_link()
                            .expect("Atelier panel insert action always carries an AtelierRef");
                        let rich_state = self.active_rich_state();
                        if let Ok(mut state) = rich_state.lock() {
                            let ref_kind = link.ref_kind.clone();
                            let ref_value = link.ref_value.clone();
                            if crate::rich_editor::renderer::rich_editor_widget::RichEditorWidget::insert_atelier_embed_at_caret(&mut state, link) {
                                let content = state.current_content_json();
                                let detail = serde_json::json!({
                                    "document_id": state.active_document_id().unwrap_or("unbound"),
                                    "after_revision": state.doc_revision(),
                                    "after_content_hash": Self::stage_content_hash(&content),
                                    "ref_kind": ref_kind,
                                    "ref_value": ref_value,
                                })
                                .to_string();
                                if attributed {
                                    self.observed.stage_action.applied_for(&target, detail);
                                }
                            } else {
                                state.interop_error = Some(
                                    "Could not insert Atelier item at the active rich-editor caret."
                                        .to_owned(),
                                );
                                if attributed {
                                    self.observed.stage_action.failed_for(
                                        &target,
                                        "atelier insert failed".to_owned(),
                                        serde_json::json!({
                                            "document_id": state.active_document_id().unwrap_or("unbound"),
                                            "ref_kind": ref_kind,
                                            "ref_value": ref_value,
                                        })
                                        .to_string(),
                                    );
                                }
                            }
                        };
                    }
                    crate::atelier_side_panel::AtelierPanelAction::PlaceOnActiveCanvas(
                        atelier_ref,
                    ) => {
                        if let Ok(mut events) = self.editor_mounts.secondary.canvas.events.lock() {
                            events.push(
                                crate::graph::canvas_board::CanvasEvent::ResolveAtelierAndPlace {
                                    atelier_ref,
                                    x: 40.0,
                                    y: 40.0,
                                },
                            );
                        }
                    }
                }
                ctx.request_repaint();
            }
        }

        // Stage is hosted only by the docked StagePaneMount. Route-to-Stage calls
        // `open_stage_surface`; rendering a second bottom host here would duplicate the stable
        // `stage-pane` AccessKit id and make its role depend on entry order.
    }

    /// Open a tab for `pane_type` (carrying optional `content_id`) on the ACTIVE pane (MT-014), the
    /// native equivalent of React `setActiveTabForPane(activePaneId, tab)`. De-duplicates by
    /// `(pane_type, content_id)` (an already-open tab is re-activated, not duplicated) via the
    /// MT-007 `TabBarState::insert_tab`. Returns `true` if a pane was targeted.
    fn open_content_on_active_pane(
        &mut self,
        pane_type: PaneType,
        content_id: Option<String>,
    ) -> bool {
        let Some(target) = self.module_target_pane() else {
            return false;
        };
        self.open_content_on_pane(target, pane_type, content_id)
    }

    /// Open a tab on one exact mounted pane. Origin-carrying interactions use this instead of
    /// consulting mutable global focus after the interaction has crossed an async/shared queue.
    fn open_content_on_pane(
        &mut self,
        target: PaneId,
        pane_type: PaneType,
        content_id: Option<String>,
    ) -> bool {
        let sidebar_block_to_bind = if matches!(pane_type, PaneType::LoomBlock) {
            content_id.as_ref().filter(|id| !id.is_empty()).cloned()
        } else {
            None
        };
        let pane_type = page_of(pane_type, content_id.as_deref());
        let doc_to_reload = if matches!(pane_type, PaneType::LoomWikiPage) {
            content_id.as_ref()
                .filter(|id| !id.is_empty() && !crate::editor_pane_factories::is_new_note_id(id)).cloned()
        } else {
            None
        };
        let collection_to_bind = if pane_type == Self::block_collections_pane_type() {
            content_id.as_ref().filter(|id| !id.is_empty()).cloned()
        } else {
            None
        };
        if let Some(bar) = self.tab_bar_states.get_mut(&target) {
            let mut tab = TabState::new(pane_type);
            tab.content_id = content_id;
            bar.insert_tab(tab);
        } else {
            return false;
        }
        self.active_pane = Some(target.clone());
        if let Some(document_id) = doc_to_reload.as_deref() {
            self.invalidate_rich_document_view_load(target.as_ref(), document_id);
        }
        if let Some(block_id) = sidebar_block_to_bind.as_deref() {
            self.editor_mounts.secondary.sidebar.show_block(block_id);
        }
        if let Some(view_block_id) = collection_to_bind.as_deref() {
            self.editor_mounts.secondary.collection.show(view_block_id);
        }
        true
    }

    /// Reset the live work-surface layout to the seeded default for `project_id` (MT-011), the native
    /// mirror of React's `defaultWorkbenchLayoutState(projectId)`. Rebuilds the two notes-first default
    /// panes (re-stamped to `project_id`), the default per-pane tab bars, the default split weights,
    /// clears the active pane and all pop-outs, and points `active_project_id` at the new project.
    ///
    /// This is called on a project switch BEFORE the lifecycle load so a project with NO stored layout
    /// shows its own fresh default — never the leaving project's panes/tabs/splits carried over (the
    /// MT-011 implementation note: "never carry over the old project's open documents"). When the
    /// entered project DOES have a stored layout, the lifecycle load then overwrites this default with
    /// the restored layout; when it does not, this fresh default is what remains.
    fn reset_to_default_layout(&mut self, project_id: &str) {
        self.cancel_reset_layout();
        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).retire_capture_context();
        self.bind_mcp_capture_owner(project_id);
        self.active_project_id = project_id.to_owned();
        // Files and notes of the old layout must not reach the next one, which has panes of the same names.
        self.layout_restore = Default::default();
        self.stage_embed_target = None;
        self.stage_embed_target_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.split_weights = SplitWeights::WORK_SURFACE_START;
        self.active_pane = None;
        self.popout_manager = PopOutManager::new();
        self.retain_lane_diagnostics_state(&|_| false);
        self.tab_bar_states = default_tab_bar_states();
        // A fresh default work surface shows the left rail OPEN and the bottom stash CLOSED (MT-014),
        // mirroring the React `defaultWorkbenchLayoutState` drawers. A subsequent lifecycle load
        // overwrites these if the entered project has stored drawer flags.
        self.left_rail_open = true;
        self.bottom_drawer_open = false;
        // A fresh default work surface starts on the MAIN module (the default code pane's module), so the
        // switcher highlight resets too. A subsequent lifecycle load overwrites this if the entered
        // project has a stored `active_module`.
        self.module_switcher.set_active(ModuleId::Main);
        self.editor_mounts.secondary.atelier_modules.lock()
            .unwrap_or_else(|p| p.into_inner()).clear();
        // Rebuild the registry from the default panes, re-stamped to the entered project so the captured
        // snapshot's pane records are self-consistent with `active_project_id`.
        {
            let mut guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            *guard = PaneRegistry::new();
            for mut record in default_panes() {
                record.project_id = project_id.to_owned();
                guard.insert(record);
            }
        }
    }

    /// Send the text that is not stored yet: the journal saves it, a note keeps it as its draft, and
    /// a new note is created with it. The tasks
    /// end with the answers.
    fn send_unsaved_text(&self) -> Vec<tokio::task::JoinHandle<()>> {
        let mounted = self.editor_mounts.secondary.journal_slot.lock().ok().and_then(|slot| slot.clone());
        let mut sent = Vec::new();
        for journal in mounted.iter().chain(self.editor_mounts.secondary.calendar.left.values()) {
            sent.extend(journal.lock().unwrap_or_else(|e| e.into_inner()).send_unsaved_text());
        }
        for state in self.editor_mounts.rich_documents.states() {
            sent.extend(state.lock().unwrap_or_else(|e| e.into_inner()).send_waiting_draft());
        }
        sent.extend(self.send_unsaved_new_notes());
        sent
    }

    /// The last text and settings are stored before the app ends, or the time for them is over.
    fn store_unsaved_text_before_exit(&mut self) {
        let mut sent = self.send_unsaved_text();
        // The settings get less time than the text: a backend that is gone must not hold the app open.
        if let (Some(choices), Some(runtime)) = (self.send_waiting_choices(), self.runtime_handle.as_ref()) {
            sent.push(runtime.spawn(async move {
                if tokio::time::timeout(CHOICES_WAIT, choices).await.is_err() {
                    tracing::warn!("the last settings were not answered by the backend before the app ended");
                }
            }));
        }
        if sent.is_empty() {
            return;
        }
        if let Some(rt) = &self.rt {
            let stored = rt.block_on(async {
                tokio::time::timeout(UNSAVED_TEXT_WAIT, wait_for_all(sent)).await.is_ok()
            });
            if !stored {
                tracing::warn!("the last text was not answered by the backend before the app ended");
            }
        }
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

    fn abort_and_drain_runtime_task<T>(
        rt: &tokio::runtime::Runtime,
        handle: tokio::task::JoinHandle<T>,
        timeout: std::time::Duration,
    ) {
        handle.abort();
        let _ = rt.block_on(async move { tokio::time::timeout(timeout, handle).await });
    }

    fn drain_runtime_task<T>(
        rt: &tokio::runtime::Runtime,
        handle: tokio::task::JoinHandle<T>,
        timeout: std::time::Duration,
    ) {
        // Persistence work is loss-sensitive. In particular, aborting a queued `spawn_blocking` task
        // before it starts would discard the operator's settings/preference write. Give it the shared
        // teardown deadline, but never let a wedged transport freeze app destruction indefinitely.
        let _ = rt.block_on(async move { tokio::time::timeout(timeout, handle).await });
    }

    fn shutdown_background_runtime_tasks(&mut self, deadline: std::time::Instant) {
        // The questions first: nothing waits for their answers any more.
        for task in [self.backend.task.take(), self.workspaces.list_task.take()].into_iter().flatten() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            Self::abort_and_drain_runtime_task(self.runtime(), task, remaining);
        }
        for task in std::mem::take(&mut self.settings.tasks) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            Self::drain_runtime_task(self.runtime(), task, remaining);
        }
        let tasks = std::mem::take(&mut self.layout.tasks);
        self.end_layout_requests(tasks, deadline.saturating_duration_since(Instant::now()));
    }

    fn shutdown_runtime_once(&mut self) {
        if self.rt.is_none() {
            self.shutdown_mcp_server();
            return;
        }
        // A language server stops over its pipes, and these belong to the runtime.
        self.editor_mounts.code_documents.shutdown_all_lsp_clients();
        let runtime_deadline = std::time::Instant::now() + self.background_runtime_shutdown_timeout;
        self.shutdown_background_runtime_tasks(runtime_deadline);
        // The backend needs the live native channel to authenticate this last request.
        if let Some(rt) = self.rt.as_ref() {
            self.local_account.end_owned_session(&self.rich_doc_base_url, rt, runtime_deadline);
        }
        self.shutdown_mcp_server();
        if let Some(rt) = self.rt.take() {
            // Consuming the runtime is essential: Runtime's ordinary Drop waits indefinitely for
            // `spawn_blocking` tasks. Use the SAME aggregate deadline as every preceding drain.
            let remaining = runtime_deadline.saturating_duration_since(std::time::Instant::now());
            rt.shutdown_timeout(remaining);
        }
    }

    /// The full all-monitors extent used for the restore-time pop-out clamp.
    pub fn monitor_extent(&self) -> egui::Rect {
        self.monitor_extent
    }

    /// Capture the FULL current work-surface layout into a [`LayoutSnapshot`] (MT-009).
    ///
    /// Collects, from the live shell state, every piece the earlier C2 MTs own:
    /// - [`split_weights`](Self) (MT-006),
    /// - [`active_pane`](Self) (MT-006),
    /// - the pane registry records (MT-005),
    /// - per-pane tab-bar state (MT-007),
    /// - pop-out geometry + open flag (MT-008).
    ///
    /// Live `HashMap`s are converted to `BTreeMap` so the snapshot (and its JSON) has deterministic
    /// key order. The pop-out `open` flag reflects the manager's current state; a popped-out pane
    /// merged back this frame (`open == false`) is captured as closed.
    pub fn capture_layout_snapshot(&self) -> LayoutSnapshot {
        let mut panes: std::collections::BTreeMap<PaneId, PaneRecord> = {
            let guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            guard
                .iter()
                .map(|(id, rec)| (id.clone(), rec.clone()))
                .collect()
        };
        let mut tab_bars: std::collections::BTreeMap<PaneId, TabBarState> = self
            .tab_bar_states
            .iter()
            .map(|(id, bar)| (id.clone(), bar.clone()))
            .collect();
        self.layout_restore.keep_unread_files(&mut tab_bars);
        // The registry follows the tab bars once per frame. A capture between a tab change and that point
        // must not store a pane record that contradicts its active tab.
        for (pane_id, bar) in &tab_bars {
            if let (Some(record), Some(tab)) = (panes.get_mut(pane_id), bar.active()) {
                mirror_active_tab(record, tab);
            }
        }

        let pop_outs: std::collections::BTreeMap<PaneId, PopOutSnapshot> = self
            .popout_manager
            .popped_out_ids()
            .into_iter()
            .filter_map(|id| {
                self.popout_manager.get(&id).map(|state| {
                    (
                        id.clone(),
                        PopOutSnapshot {
                            geometry: state.place,
                            open: state.open,
                        },
                    )
                })
            })
            .collect();

        let mut snapshot = LayoutSnapshot::new(
            self.active_project_id.clone(),
            self.split_weights,
            self.active_pane.clone(),
            self.module_switcher.active(),
            panes,
            tab_bars,
            pop_outs,
        )
        .with_drawers(DrawersState {
            project: self.left_rail_open,
            bottom: self.bottom_drawer_open,
        });
        snapshot.pane_modules = self.editor_mounts.secondary.atelier_modules.lock()
            .unwrap_or_else(|p| p.into_inner()).iter()
            .filter(|(id, _)| snapshot.panes.contains_key(*id))
            .map(|(id, module)| (id.clone(), *module)).collect();
        if let Some(owner)=&self.kumihimo_host {
            let mut owner=owner.lock().unwrap_or_else(|error|error.into_inner());
            let mut pane_ids:Vec<_>=snapshot.panes.keys().cloned().collect();pane_ids.sort();
            let captured=owner.synchronize_snapshot(&pane_ids,&self.tab_bar_states,self.split_weights).and_then(|()|owner.capture());
            snapshot.kumihimo=match captured {
                Ok(Some(layout))=>Some(handshake_layout_snapshot::KumihimoLayoutState::Captured {layout}),
                Ok(None)=>None,
                Err(reason)=>Some(handshake_layout_snapshot::KumihimoLayoutState::CaptureFailed {reason}),
            };
        }
        snapshot.workspace_folder = self.workspaces.list.chosen_root(&self.active_project_id);
        if let Some(ctx) = &self.frame_ctx {
            snapshot.view = crate::person_view::current(ctx);
        }
        snapshot
    }

    /// Give the workspace the folder stored with its layout. Returns whether another one is chosen by now,
    /// which then has to be stored.
    fn restore_workspace_folder(&mut self, stored: &str) -> bool {
        let workspace = self.active_project_id.as_str();
        self.workspaces.list.restore_workspace_root(workspace, stored);
        if self.workspaces.list.chosen_root(workspace).is_some_and(|chosen| chosen != stored) {
            return true;
        }
        if self.workspaces.list.workspace_root_text(workspace).is_err() {
            self.quick_switcher_nav_status = Some(Self::folder_gone_text(stored));
        }
        false
    }

    fn folder_gone_text(folder: &str) -> String {
        let folder = handshake_code_editor_files::plain(std::path::Path::new(folder));
        format!("The folder of this workspace is gone: {folder}. Choose it again with FILE > Open Workspace.")
    }

    /// Apply a restored [`LayoutSnapshot`] to the live shell (MT-009), the inverse of
    /// [`capture_layout_snapshot`](Self::capture_layout_snapshot).
    ///
    /// `monitor_extent` is the FULL virtual-desktop / all-monitors bounding rect; every restored
    /// pop-out geometry is clamped against it ONCE here (the MT-008-deferred restore clamp), so a
    /// position saved off a now-disconnected monitor reopens at the fallback position instead of
    /// off-screen, while a legitimate second-monitor position is preserved.
    ///
    /// Returns `Err(_)` (without mutating any state) if the snapshot fails validation, so a caller
    /// can fall back to last-known-good / default rather than applying a corrupt layout. Applying is
    /// all-or-nothing: validation happens before any field is written.
    pub fn apply_layout_snapshot(
        &mut self,
        snapshot: LayoutSnapshot,
        monitor_extent: egui::Rect,
    ) -> Result<(), crate::layout_persistence::LayoutError> {
        crate::layout_persistence::validate_snapshot(&snapshot)?;
        let scope=self.kumihimo_scope(&snapshot.project_id)
            .map_err(|error|crate::layout_persistence::LayoutError::Serde(error.to_string()))?;
        let prepared=match &snapshot.kumihimo {
            Some(handshake_layout_snapshot::KumihimoLayoutState::Captured {layout})=>
                crate::kumihimo::NativeHost::from_saved(layout,scope,snapshot.split_weights),
            Some(handshake_layout_snapshot::KumihimoLayoutState::CaptureFailed {reason})=>Err(reason.clone()),
            None=>crate::kumihimo::NativeHost::new().and_then(|mut owner|{owner.rebind_scope(scope)?;Ok(owner)}),
        }.map_err(crate::layout_persistence::LayoutError::Serde)?;
        // A pop-out comes back where it was, or on a screen. With real windows the system says what is on
        // one; `monitor_extent` is the screen of the main window alone and serves where there are none.
        let screen_scale = self.frame_ctx.as_ref().filter(|ctx| !ctx.embed_viewports())
            .map(egui::Context::pixels_per_point);
        let snapshot = match screen_scale {
            Some(_) => snapshot,
            None => snapshot.clamp_pop_outs_to(monitor_extent),
        };

        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).retire_capture_context();
        self.bind_mcp_capture_owner(&snapshot.project_id);
        self.active_project_id = snapshot.project_id;
        // Belt-and-suspenders (MT-009): clamp both split axes in-range BEFORE the first render frame so
        // a restored blob with out-of-range weights never shows even a one-frame raw window. The render
        // seam also clamps, but clamping the in-memory weights here closes that one-frame gap.
        self.split_weights = SplitWeights {
            vertical: crate::split_layout::clamp_split(snapshot.split_weights.vertical),
            horizontal: crate::split_layout::clamp_split(snapshot.split_weights.horizontal),
        };
        self.active_pane = snapshot.active_pane;
        // Restore the collapsible-drawer flags (MT-014): the left-rail open flag and the bottom stash
        // drawer flag, so a reopened project shows the rail in the state it was left.
        self.left_rail_open = snapshot.drawers.project;
        self.bottom_drawer_open = snapshot.drawers.bottom;
        if let Some(ctx) = &self.frame_ctx {
            crate::person_view::restore(ctx, &snapshot.view);
        }
        // Restore the active MODULE highlight (MT-012) so a reopened project shows the module it was
        // left on, not the default. The pane tab bars are restored from the snapshot below, so we only
        // need to re-point the switcher highlight here.
        self.module_switcher.set_active(snapshot.active_module);

        // Rebuild the registry from the snapshot records (single source of truth). `insert` reassigns
        // stable AccessKit ids, so out-of-process steering keeps working after a restore.
        {
            let mut guard = self
                .pane_registry
                .lock()
                .expect("pane registry mutex poisoned");
            *guard = PaneRegistry::new();
            for (_id, record) in snapshot.panes {
                guard.insert(record);
            }
        }

        // Restore per-pane tab state.
        self.retain_lane_diagnostics_state(&|_| false);
        self.tab_bar_states = snapshot.tab_bars.into_iter().collect();
        for bar in self.tab_bar_states.values_mut() {
            bar.retype_tabs(page_of);
        }
        let legacy_module_binding = snapshot.pane_modules.is_empty();
        *self.editor_mounts.secondary.atelier_modules.lock()
            .unwrap_or_else(|p| p.into_inner()) = snapshot.pane_modules.into_iter()
                .filter(|(id, _)| self.tab_bar_states.contains_key(id)).collect();
        if legacy_module_binding {
            self.sync_atelier_module();
        } else {
            self.sync_atelier_tab(self.module_switcher.active());
        }

        // Restore pop-outs: reopen the ones that were open at their (clamped) geometry. A pop-out
        // saved as closed is simply not reopened.
        self.popout_manager = PopOutManager::new();
        for (id, snap) in snapshot.pop_outs {
            if snap.open {
                let geometry = screen_scale.map_or(snap.geometry, |scale| snap.geometry.on_a_screen(scale));
                self.popout_manager.pop_out(id, geometry);
            }
        }

        if let Some(owner)=&self.kumihimo_host {
            let mut owner=owner.lock().unwrap_or_else(|error|error.into_inner());
            owner.shutdown();*owner=prepared;
        } else {self.kumihimo_host=Some(Arc::new(Mutex::new(prepared)));}
        if let Some(day) = self.kept_journal_day() {
            self.show_journal_day(day);
        }
        Ok(())
    }

    /// Drive the app's REAL `popout_manager` exactly as the immediate viewport callback does when the
    /// OS title-bar close button (`ViewportInfo::close_requested`) fires for a detached pop-out: mark
    /// the pane's pop-out `open = false`. The next `ui()` frame's `show_all` drain then removes the
    /// entry, so `is_popped_out(pane)` flips to `false` through the app's own update loop — not a
    /// throwaway manager. Mirrors the `close_requested -> request_close` wiring in
    /// [`PopOutManager::show_all`]; this is the OS-close driver seam (parallel to [`request_pop_out`],
    /// the pop-out driver seam) that lets a test or an out-of-process driver simulate the native close
    /// without a real winit window. Returns `true` if a pop-out existed for `pane_id`.
    ///
    /// [`request_pop_out`]: HandshakeApp::request_pop_out
    pub fn request_os_close(&mut self, pane_id: &PaneId) -> bool {
        self.popout_manager.request_os_close(pane_id)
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
        motion_preference::apply_motion_preference(ctx, self.settings.state.current.reduce_motion);
        if self.capturing_snapshot || self.last_applied_theme == Some(self.current_theme) {
            return false;
        }
        // Overrides are empty in MT-003 (loaded from the backend settings API in a later MT).
        let palette = self.current_theme.palette();
        theme::apply_to_ctx(&palette, ctx);
        self.last_applied_theme = Some(self.current_theme);
        true
    }

    /// Render the top-bar "Handshake" identity as a real egui widget with the fixed
    /// `ChromeWidget::TitleBar` id, then emit a LIVE AccessKit node (Role::TitleBar +
    /// author_id `shell.chrome.title-bar` + label) into the frame's accessibility tree.
    ///
    /// We allocate via `ui.interact` with the fixed id (rather than `ui.heading`, whose id is
    /// auto-generated) so the node carries a stable `NodeId` AND is registered in egui's parent
    /// map, which is what makes `emit_chrome_node` attach it under the title panel instead of the
    /// root. This is the chrome counterpart to the MT-005 pane emission and closes the MT-002 gap
    /// where the title existed visually but only carried egui's default (author_id-less) node.
    fn title_identity(&self, ui: &mut egui::Ui) {
        let label = "Handshake";
        let chrome = ChromeWidget::TitleBar;
        let id = chrome.egui_id();

        let font = egui::FontId::proportional(20.0); // heading-sized
        let galley = ui
            .painter()
            .layout_no_wrap(label.to_owned(), font, ui.visuals().text_color());
        let (rect, _response) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            ui.painter()
                .galley(rect.min, galley, ui.visuals().text_color());
        }
        // Reserve the fixed id in egui's interaction/parent map so the live node attaches correctly.
        ui.interact(rect, id, egui::Sense::hover());

        accessibility::emit_chrome_node(ui.ctx(), chrome, id, label);
    }

    /// MT-021 Surface 10: render the bottom status bar's health SEGMENT as a right-clickable widget
    /// that opens the status-bar-segment context menu, and dispatch the confirmed action. Reuses the
    /// EXISTING `ChromeWidget::StatusBar` fixed id + `shell.chrome.status-bar` author_id (so the MT-025
    /// default snapshot does not gain a node — the menu is closed by default), but allocates the segment
    /// with `Sense::click()` so it reports `secondary_clicked()` for the menu open. The node stays NAMED
    /// (its author_id), so the MT-025 interactive gate stays green even though it is now clickable.
    ///
    /// Returns the typed menu action confirmed this frame (the caller applies it after the panel closes,
    /// so the menu closure never holds `&mut self`).
    fn status_bar_segment(
        &self,
        ui: &mut egui::Ui,
        text: &str,
    ) -> Option<crate::context_menu_surfaces::StatusBarMenuAction> {
        use crate::context_menu_surfaces::{
            status_bar_action_for_id, status_bar_context_items, StatusBarSegmentState,
        };
        let chrome = ChromeWidget::StatusBar;
        let id = chrome.egui_id();
        let segment_id = "health"; // the live status bar's one segment today (backend health).

        let font = egui::TextStyle::Body.resolve(ui.style());
        let galley = ui
            .painter()
            .layout_no_wrap(text.to_owned(), font, ui.visuals().text_color());
        // Allocate with Sense::hover() (NOT click) so the auto-id allocation node is non-interactive;
        // the ONE clickable node is the interact at the FIXED chrome id below (which carries the stable
        // author_id), so the MT-025 interactive-naming gate stays green (no unnamed clickable node).
        let (rect, _response) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            ui.painter()
                .galley(rect.min, galley, ui.visuals().text_color());
        }
        // The addressable, secondary-clickable segment node at the FIXED chrome id (stable author_id).
        let seg_resp = ui.interact(rect, id, egui::Sense::click());
        // Keep the existing chrome node identity (Role::Status + stable author_id + live text).
        accessibility::emit_chrome_node(ui.ctx(), chrome, id, text);

        let state = StatusBarSegmentState {
            segment_id: segment_id.to_owned(),
            segment_label: text.to_owned(),
            visible: !self.statusbar_hidden.contains(segment_id),
            related_panel_name: statusbar_related_panel_name(segment_id),
        };
        let mut action = None;
        let menu = crate::context_menu::ContextMenu::new("statusbar")
            .items(status_bar_context_items(&state));
        crate::context_menu::offer_to_model(&seg_resp);
        if let Some(confirmed_id) = menu.show_on(&seg_resp) {
            action = status_bar_action_for_id(confirmed_id, &state);
        }
        // Shift+F10 keyboard-open parity when the segment is focused.
        if seg_resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::F10) && i.modifiers.shift)
        {
            crate::context_menu::request_open(ui.ctx(), seg_resp.id, seg_resp.rect.left_bottom());
        }
        action
    }

    /// MT-030: render the quick-switcher NAVIGATION status as a SECOND, persistent status-bar segment
    /// and emit it as a LIVE AccessKit node so the editor-pane typed seam is actually PERCEIVABLE after
    /// the overlay closes — by the operator (a rendered status-bar label) AND by a swarm agent reading
    /// the AccessKit tree (`quick-switcher.nav-status`, `Role::Status`). Before this segment existed the
    /// seam status lived only in a private getter that no UI/AccessKit consumer read, so selecting a
    /// document/symbol hit was an OBSERVABLE silent no-op. Reuses the `ChromeWidget::QuickSwitcherNavStatus`
    /// fixed id + `emit_chrome_node` (the same live-node mechanism as the health segment + title bar).
    ///
    /// No-op (renders nothing, emits no node) when `quick_switcher_nav_status` is `None`, so the default
    /// MT-025 snapshot does not gain a node and a successful `Opened` dispatch leaves the bar clean.
    fn quick_switcher_nav_status_segment(&self, ui: &mut egui::Ui) {
        let Some(text) = self.quick_switcher_nav_status.as_deref() else {
            return;
        };
        let chrome = ChromeWidget::QuickSwitcherNavStatus;
        // Use the theme's subtle text token (no Color32 literal — theme guard) so the seam status is
        // visibly distinct from the primary health text without a hard-coded color.
        let color = self.current_theme.palette().text_subtle;
        // Render a REAL egui `Label` widget: egui creates a genuine live accessibility node for it this
        // frame (Role::Label, the painted text), and its `Response::id` is the node egui keys builders
        // by — so `accesskit_node_builder` for that id deterministically enriches THIS node (not a
        // fallback) with the stable `author_id` + the `Status` role a swarm agent addresses. (A synthetic
        // high-entropy id with no backing widget node attaches the label to the wrong/focused node.)
        let rich = egui::RichText::new(text).color(color);
        let response = ui.add(egui::Label::new(rich).sense(egui::Sense::hover()));
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(chrome.role());
            node.set_author_id(chrome.author_id().to_owned());
            node.set_label(text.to_owned());
        });
    }

    /// MT-035 V4: persistent mounted status for the unified undo scope. The compact label keeps the
    /// operator informed while the full identity/count/transition object is projected into this same
    /// stable AccessKit node for Argus.
    fn mt035_undo_status_segment(&self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let baseline = self.undo_baseline(ctx);
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let transition = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.last_undo_transition().cloned()
        })
        .flatten();
        let text = if let Some(pending) = baseline.pending.as_ref() {
            format!("Undo pending: {}", pending.description)
        } else if let Some(transition) = transition.as_ref() {
            let state = if transition.result.ok {
                match transition.operation {
                    crate::interop::interaction_bus::UndoTransitionOperation::CompensationSettled => {
                        "settled"
                    }
                    crate::interop::interaction_bus::UndoTransitionOperation::CompensationCancelled => {
                        "cancelled"
                    }
                    crate::interop::interaction_bus::UndoTransitionOperation::LocalUndo => "local",
                    crate::interop::interaction_bus::UndoTransitionOperation::CrossPaneUndo => "cross",
                }
            } else {
                "blocked"
            };
            format!(
                "Undo {state}: local {} · cross {}",
                baseline.local_count, baseline.cross_count
            )
        } else {
            format!(
                "Undo: local {} · cross {}",
                baseline.local_count, baseline.cross_count
            )
        };
        let state_value = self.undo_state_value(ctx);
        let response = ui
            .add(egui::Label::new(
                egui::RichText::new(&text).color(self.current_theme.palette().text_subtle),
            ))
            .on_hover_text(&state_value);
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id(observed_actions::UNDO_STATE_AUTHOR_ID.to_owned());
            node.set_label(text);
            node.set_value(state_value);
        });
    }

    /// Render the mounted code editor's language-server lifecycle as a compact status-bar segment.
    /// `NotProbed` stays absent in runtime-less shells so existing default snapshots do not gain a fake
    /// status; every configured/attached/restarting/absent state is visible to both the operator and an
    /// AccessKit/Argus consumer.
    fn lsp_status_segment(&self, ui: &mut egui::Ui) {
        let text = match &self.lsp_attach {
            LspAttachState::NotProbed => return,
            LspAttachState::Configured {
                command,
                language_id,
            } => format!("LSP {language_id}: configured ({command})"),
            LspAttachState::Initializing {
                command,
                language_id,
            } => format!("LSP {language_id}: initializing ({command})"),
            LspAttachState::Attached {
                command,
                language_id,
            } => format!("LSP {language_id}: attached ({command})"),
            LspAttachState::Restarting {
                command,
                language_id,
            } => format!("LSP {language_id}: restarting ({command})"),
            LspAttachState::Absent {
                language_id,
                probed_command,
            } if probed_command.is_empty() => format!("LSP {language_id}: unsupported"),
            LspAttachState::Absent {
                language_id,
                probed_command,
            } => format!("LSP {language_id}: unavailable ({probed_command})"),
        };
        let color = self.current_theme.palette().text_subtle;
        let response = ui.add(egui::Label::new(egui::RichText::new(&text).color(color)));
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id(CODE_EDITOR_LSP_STATUS_AUTHOR_ID.to_owned());
            node.set_label(text);
        });
    }

    /// WP-KERNEL-012 MT-100: render the terminal-launch outcome as a compact status segment. The full
    /// typed request/error stays in `backend_client`; this bar surface is the operator/model-visible
    /// signal that selecting the terminal affordance hit `EndpointMissing`, not a silent no-op.
    fn terminal_launch_status_segment(&self, ui: &mut egui::Ui) {
        let Some(text) = self.terminal_launch_status.as_deref() else {
            return;
        };
        let shown = if text.contains("not available") {
            "Terminal: Not available in this version."
        } else {
            text
        };
        let color = self.current_theme.palette().text_subtle;
        let response = ui
            .add(egui::Label::new(egui::RichText::new(shown).color(color)))
            .on_hover_text(text);
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id(TERMINAL_LAUNCH_STATUS_AUTHOR_ID.to_owned());
            node.set_label(text.to_owned());
        });
    }

    /// Apply a confirmed status-bar-segment menu action (MT-021). `segment_id` is the right-clicked
    /// segment; `display_text` its current text (for Copy). Returns `true` when app state changed (so
    /// the caller can repaint). `OpenPanel` opens the segment's related pane on the active pane.
    fn apply_status_bar_action(
        &mut self,
        ctx: &egui::Context,
        segment_id: &str,
        display_text: &str,
        action: crate::context_menu_surfaces::StatusBarMenuAction,
    ) -> bool {
        use crate::context_menu_surfaces::StatusBarMenuAction as A;
        match action {
            A::CopySegment => {
                ctx.copy_text(display_text.to_owned());
                false
            }
            A::ToggleVisibility { target } => {
                if target {
                    self.statusbar_hidden.remove(segment_id);
                } else {
                    self.statusbar_hidden.insert(segment_id.to_owned());
                }
                true
            }
            A::OpenPanel => match statusbar_related_pane_type(segment_id) {
                Some(pane_type) => self.open_content_on_active_pane(pane_type, None),
                None => {
                    tracing::warn!(
                        "statusbar.open_panel: segment {segment_id} has no related pane"
                    );
                    false
                }
            },
            A::Refresh => {
                // Re-fetch the segment's data. For the health segment, spawn a fresh /health poll on
                // the runtime (OFF the UI thread — HBR-QUIET), the same fire-once poll the ctor uses.
                if segment_id == "health" {
                    self.backend.state.ask_now();
                    return true;
                }
                false
            }
        }
    }

    fn reset_account_workspace(&mut self, ctx: &egui::Context) {
        self.workspaces.editor = None;
        self.finish_unsaved_code();
        self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).retire_capture_context();
        self.rebind_atelier_client(None);
        {
            let windows = self.mcp_windows.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for pane_id in self.popout_argus_epochs.keys() {
                windows.unregister(&crate::popout_window::argus_window_id(pane_id));
            }
        }
        self.retain_unconfirmed_cloud_login();
        crate::settings_dialog::clear_cloud_key_state(ctx, &mut self.cloud_models);
        self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
            &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
        for task in self.layout.tasks.drain(..) {
            task.abort();
        }
        if let Some(task) = self.backend.task.take() {
            task.abort();
        }
        for task in self.settings.tasks.drain(..) {
            task.abort();
        }
        let Some(rt) = self.rt.take() else {
            return;
        };
        let mut fresh = Self::fresh_production_shell(
            rt,
            self.diag_session.take(),
            self.gpu_info.clone(),
            &self.rich_doc_base_url,
        );
        fresh.local_account = std::mem::take(&mut self.local_account);
        // Every request belongs to an account that has just ended.
        fresh.workspaces = workspaces::WorkspaceHost::following(std::mem::take(&mut self.workspaces));
        fresh.account_has_private_state = fresh.local_account.context().is_some();
        fresh.mcp_server = self.mcp_server.take();
        fresh.mcp_durability = self.mcp_durability.clone();
        fresh.mcp_durability_generation = self.mcp_durability_generation;
        fresh.mcp_token = self.mcp_token.clone();
        fresh.mcp_snapshot = self.mcp_snapshot.clone();
        fresh.mcp_windows = self.mcp_windows.clone();
        fresh.cloud_epoch = self.cloud_epoch;
        fresh.cloud_uncertain_login_owners = std::mem::take(&mut self.cloud_uncertain_login_owners);
        fresh.mcp_action_channel = self.mcp_action_channel.clone();
        fresh.palmistry = self.palmistry.take();
        fresh.diagnostic_provenance = self.diagnostic_provenance.take();
        if let Some(provenance) = &fresh.diagnostic_provenance {
            provenance.invalidate();
        }
        fresh.frame_counter = self.frame_counter;
        fresh.heartbeat_clock = self.heartbeat_clock;
        fresh.current_theme = self.current_theme;
        fresh.native_editor_participant_actor_id = self.native_editor_participant_actor_id.clone();
        fresh.frame_ctx = Some(ctx.clone());
        if let Ok(mut snapshot) = fresh.mcp_snapshot.lock() {
            *snapshot = empty_snapshot();
        }
        if let Ok(mut channel) = fresh.mcp_action_channel.lock() {
            channel.reject_queued_for_operator_input();
        }
        for motion_ctx in [
            Some(ctx),
            self.frame_ctx.as_ref(),
            self.settings_detached_context.as_ref(),
            self.settings_effect_context.as_ref(),
        ].into_iter().flatten() {
            motion_preference::apply_motion_preference(motion_ctx, false);
        }
        let waiting = crate::event_emitter::waiting_frame_events(ctx)
            + crate::interop::InteractionBus::get_or_init(ctx).lock().unwrap_or_else(|e| e.into_inner()).waiting_events();
        ctx.data_mut(|data| data.clear());
        crate::interop::InteractionBus::get_or_init(ctx).lock().unwrap_or_else(|e| e.into_inner()).report_dropped_events(waiting);
        let base = self.rich_doc_base_url.clone();
        let handle = fresh.runtime().handle().clone();
        fresh.bind_backend_clients(&base, handle.clone());
        let account = fresh.local_account.context().cloned();
        fresh.layout = layout_saving::LayoutHost::new(LayoutBackend::new(&base, LAYOUT_SCHEMA_ID, account.clone()));
        fresh.settings = settings_saving::SettingsHost::new(SettingsBackend::new(&base, account));
        if fresh.local_account.context().is_some() {
            fresh.refetch_workspaces();
        }
        *self = fresh;
    }

    /// The line at the top that says what waits for the person, and the place that a click asked for.
    fn show_waiting_items(&mut self, ctx: &egui::Context) {
        if !self.workspace_is_open() {
            return;
        }
        if !self.capturing_snapshot {
            self.waiting_items.poll(ctx, &self.active_project_id);
        }
        self.waiting_items.show_line(ctx, !self.capturing_snapshot);
        if self.capturing_snapshot {
            return;
        }
        match self.waiting_items.take_open() {
            Some(crate::waiting_items::Open::Work { execution_id, stage_id }) => {
                if let Some(chat) = &self.operator_chat_inventory_refresh {
                    chat.open_waiting_approval(&execution_id, &stage_id);
                }
                self.navigate_to_tab("operator-chat");
            }
            Some(crate::waiting_items::Open::Jobs) => {
                self.open_content_on_active_pane(PaneType::Jobs, None);
            }
            None => {}
        }
    }

    /// What the import of crash reports told about earlier runs, after the login. Closing only hides it.
    fn show_crash_notices(&mut self, ctx: &egui::Context) {
        let notices = crate::internal_diagnostics::crash_notices();
        if notices.is_empty() {
            return;
        }
        // Settings are drawn only behind an open workspace.
        let settings_reachable = self.local_account.context().is_some_and(|account| account.is_active())
            && self.workspace_is_open();
        let mut show_record = false;
        egui::TopBottomPanel::top("handshake_crash_notices").show(ctx, |ui| {
            egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                for notice in &notices {
                    let line = format!("{}.", crate::internal_diagnostics::plain_crash_notice(notice));
                    ui.label(egui::RichText::new(line).color(ui.visuals().warn_fg_color));
                }
                ui.label("Nothing is asked of you.");
                crate::waiting_items::details_fold(ui, "crash-notices.details", |ui| {
                    for notice in &notices {
                        ui.label(notice);
                    }
                });
            });
            ui.horizontal_wrapped(|ui| {
                let close = ui.button("Close");
                crate::accessibility::emit_interactive_node(ctx, close.id, "crash-notices.close");
                if !self.capturing_snapshot && close.clicked() {
                    crate::internal_diagnostics::close_crash_notices();
                    crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, "crash-notices.close");
                }
                let record = ui
                    .add_enabled(settings_reachable, egui::Button::new("Show record"))
                    .on_disabled_hover_text("Open a workspace first.");
                crate::accessibility::emit_interactive_node(ctx, record.id, "crash-notices.show-record");
                show_record = !self.capturing_snapshot && record.clicked();
            });
        });
        if show_record {
            self.open_settings();
            self.engine_profiles.begin_open(self.settings_open_count);
            self.engine_profiles.show_section("diagnostics");
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, "crash-notices.show-record");
        }
    }

    /// MT-227: what the app knows about the backend it started or found, and the action to start it again.
    fn show_own_backend_line(&self, ctx: &egui::Context) {
        let Some(backend) = crate::own_backend::current() else {
            return;
        };
        let Some((text, offers_start)) = backend.notice(self.backend_is_down()) else {
            return;
        };
        egui::TopBottomPanel::bottom("handshake_own_backend_line").show(ctx, |ui| {
            // The button is placed first, from the right: the text can hold a whole folder path, which wraps
            // in the width that is left instead of pushing the button out of the window.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                if offers_start {
                    let button = ui.small_button("Start again");
                    ui.ctx().accesskit_node_builder(button.id, |node| {
                        node.set_author_id("status.own-backend.start-again".to_owned());
                    });
                    if button.clicked() {
                        backend.start_again();
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                    let color = self.current_theme.palette().text_subtle;
                    let response =
                        ui.add(egui::Label::new(egui::RichText::new(&text).color(color)).wrap());
                    ui.ctx().accesskit_node_builder(response.id, |node| {
                        node.set_role(egui::accesskit::Role::Status);
                        node.set_author_id("status.own-backend".to_owned());
                        node.set_label(text.clone());
                    });
                });
            });
        });
        if backend.is_starting() {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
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
            self.swarm_concurrency_pending = None;
            self.swarm_model_sessions = crate::settings_dialog::SwarmModelSessionsSettingsState::default();
            self.retain_unconfirmed_cloud_login();
            self.cloud_cli_start_in_flight = false;
            self.clear_cloud_edit_state();
            self.settings_detached_context=None;
            crate::settings_dialog::clear_cloud_key_state(ctx, &mut self.cloud_models);
            self.cloud_models = crate::settings_dialog::CloudModelsSettingsState::default();
            self.cloud_access_client = None;
            self.settings_detached = false;
            self.settings_detached_exit_pending = None;
            self.mcp_windows.lock().unwrap_or_else(|p| p.into_inner()).unregister(
                &crate::popout_window::argus_window_id(crate::settings_dialog::SETTINGS_POPOUT_KEY));
            if let Ok(mut queue) = self.cloud_access_cell.lock() {
                queue.clear();
            }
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
                            self.editor_mounts
                                .secondary
                                .fr_fetch_started
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                            self.editor_mounts
                                .secondary
                                .fr_delivered
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                            self.editor_mounts
                                .secondary
                                .fr_load_requested
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                            if let Ok(mut pane) = self.editor_mounts.secondary.fr_pane.lock() {
                                *pane = crate::flight_recorder_pane::FlightRecorderPane::new(
                                    std::sync::Arc::new(
                                        self.editor_mounts.secondary.fr_fetch.clone(),
                                    ),
                                    ring,
                                );
                            }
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
            .and_then(|chord| handshake_code_editor_text_input::keymap_settings::KeymapSettings::chord_from_str(chord).ok())
            .is_some_and(|chord| {
                use handshake_code_editor_text_input::{keymap::mod_chord, Key};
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
                        self.apply_settings_outcome(crate::settings_dialog::SettingsOutcome::ThemeChanged(
                            handshake_app_state_settings::model::WorkspaceTheme::from(self.current_theme),
                        ));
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
                        self.lsp_status_segment(ui);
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
        // MT-046 IC-08: after both mounted editors have rendered, fan the one live operator query through
        // both native find engines and publish their typed result pair on the shared InteractionBus.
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
                            let rect = ctx.input(|input| input.viewport().outer_rect).map(|rect| {
                                let scale = ctx.pixels_per_point();
                                ((rect.min.x * scale).round() as i32, (rect.min.y * scale).round() as i32,
                                 (rect.max.x * scale).round() as i32, (rect.max.y * scale).round() as i32)
                            });
                            crate::mcp::screenshot::record_viewport_window_handle(&windows, &window_id, *epoch, ctx, title, rect);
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
            let stable_targets: Vec<PendingTabCloseTarget> = popout_tab_close_requests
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

    /// Render a popped-out pane's body (tab bar + factory content) inside its detached viewport's
    /// `CentralPanel`. This is the SAME render path the main split uses for a docked pane (tab bar
    /// strip on top, factory body below, live AccessKit pane node emitted), so a popped-out pane is
    /// rendered from the one registry source of truth and remains addressable out-of-process by its
    /// stable `author_id` — only the host window changed (MT-008 / HBR-SWARM accessibility).
    #[allow(clippy::too_many_arguments)]
    fn render_popout_body(
        ctx: &egui::Context,
        pane_id: &PaneId,
        registry: &Arc<Mutex<PaneRegistry>>,
        factories: &HashMap<PaneType, Box<dyn PaneFactory>>,
        fallback_key: &PaneType,
        tab_bar_states: &mut HashMap<PaneId, TabBarState>,
        tab_colors: TabBarColors,
        active_module: ModuleId,
        header_colors: PaneHeaderColors,
        header_palette: &crate::theme::HsPalette,
        pane_status: &HashMap<PaneId, PaneStatus>,
        popout_lock_requests: &mut Vec<PaneId>,
        popout_tab_close_requests: &mut Vec<TabCloseRequest>,
    ) {
        // MT-035 detached-viewport focus authority: the shell's docked `active_pane` cannot represent a
        // focused OS pop-out. A focused detached viewport therefore publishes its own pane id and owns
        // the three unified-undo shortcuts before its factory renders. Consuming here gives every pane
        // type (including Graph/Canvas/Stage) the same local-first/cross fallback as docked panes and
        // prevents Code/Rich widgets from double-dispatching the same key event.
        if ctx.input(|input| input.viewport().focused.unwrap_or(false)) {
            let cross_only = tab_bar_states
                .get(pane_id)
                .and_then(|bar| bar.active())
                .map(|tab| Self::undo_surface_is_cross_only(&tab.pane_type))
                .or_else(|| {
                    registry.lock().ok().and_then(|guard| {
                        guard
                            .get(pane_id)
                            .map(|record| Self::undo_surface_is_cross_only(&record.pane_type))
                    })
                })
                .unwrap_or(false);
            Self::dispatch_popout_undo_shortcuts(ctx, pane_id, cross_only);
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let guard = registry.lock().expect("pane registry mutex poisoned");
            let Some(record) = guard.get(pane_id) else {
                // The pane was removed from the registry while popped out: show nothing rather than
                // panic. (Closing a popped-out pane is an MT-019+ concern; this is the safe default.)
                return;
            };
            let node_id = guard.accesskit_id(pane_id).map(|n| n.0).unwrap_or(0);
            let pane_egui_id = unsafe { egui::Id::from_high_entropy_bits(node_id) };
            let factory = factories
                .get(&record.pane_type)
                .or_else(|| factories.get(fallback_key))
                .expect("placeholder fallback factory always registered")
                .as_ref();
            // A pane whose last tab was closed is empty, as when docked.
            let closed = tab_bar_states.get(pane_id).is_some_and(|bar| bar.tabs.is_empty())
                || (record.pane_type == PaneType::SwarmLaneDiagnostics
                    && tab_bar_states.get(pane_id).and_then(TabBarState::active).is_none());
            let (role, label) = if closed {
                (egui::accesskit::Role::Pane, "Empty pane".to_owned())
            } else {
                (factory.accesskit_role(), record.pane_type.label())
            };
            let locked = record.lock_state == LockState::Locked;

            // Carve, from the TOP: MT-013 header strip, then MT-007 tab strip, then the body — the SAME
            // stack the docked pane uses, so a popped-out pane keeps its header binding + tab badges.
            let owner=match crate::kumihimo::owner(ui.ctx()) { Ok(owner)=>owner,Err(error)=>{ui.label(error);return;} };
            let mut owner=owner.lock().unwrap_or_else(|error|error.into_inner());
            let projection=match owner.project(egui::ViewportId::from_hash_of(pane_id.as_ref()),&[pane_id.clone()],ui.available_rect_before_wrap(),SplitWeights::default()) {
                Ok(projection)=>projection,Err(error)=>{ui.label(error);return;}
            };
            if let Err(error)=owner.reconcile_tabs(egui::ViewportId::from_hash_of(pane_id.as_ref()),tab_bar_states) {ui.label(error);return;}
            drop(owner);
            let Some((_,full))=projection.panes.first().cloned() else{return;};
            let header_h = PANE_HEADER_HEIGHT.min(full.height());
            let header_rect =
                egui::Rect::from_min_max(full.min, egui::pos2(full.right(), full.top() + header_h));
            let after_header_top = full.top() + header_h;
            let tab_h = TAB_BAR_HEIGHT.min((full.bottom() - after_header_top).max(0.0));
            let tab_rect = egui::Rect::from_min_max(
                egui::pos2(full.left(), after_header_top),
                egui::pos2(full.right(), after_header_top + tab_h),
            );
            let body_rect = egui::Rect::from_min_max(
                egui::pos2(full.left(), after_header_top + tab_h),
                full.max,
            );

            // MT-013 header: active-tab title binding + lock control (parity with the docked pane). The
            // pop-out header disables "Pop Out Pane" because the pane is already detached, and collects
            // lock toggles for the parent frame to apply after the viewport callback returns.
            {
                let active_tab_label: String = tab_bar_states
                    .get(pane_id)
                    .and_then(|bar| bar.active().map(|t| t.label()))
                    .unwrap_or_default();
                let mut header_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(("popout-pane-header", node_id))
                        .max_rect(header_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                header_ui.set_clip_rect(header_rect);
                // A popped-out pane is by definition not the only pane (it detached FROM the grid), so
                // `is_last_pane=false`; its header context menu's Close Pane stays future-target/disabled
                // either way.
                let resp = PaneHeader::show(
                    &mut header_ui,
                    pane_id.as_ref(),
                    &active_tab_label,
                    locked,
                    false,
                    header_colors,
                    pane_status.get(pane_id).copied().unwrap_or_default(),
                    header_palette,
                    false,
                );
                if resp.lock_toggled {
                    popout_lock_requests.push(pane_id.clone());
                }
            }

            if let Some(tab_state) = tab_bar_states.get(pane_id) {
                let mut tab_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(("popout-tab-bar", node_id))
                        .max_rect(tab_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                tab_ui.set_clip_rect(tab_rect);
                let resp = TabBar::show(&mut tab_ui, tab_state, tab_colors, active_module);
                if let Some(index) = resp.closed_index {
                    popout_tab_close_requests.push(TabCloseRequest {
                        pane_id: pane_id.clone(),
                        tab_index: index,
                    });
                }
                if let Some(keep) = resp.close_others_index {
                    for index in (0..tab_state.tabs.len()).rev() {
                        if index != keep {
                            popout_tab_close_requests.push(TabCloseRequest {
                                pane_id: pane_id.clone(),
                                tab_index: index,
                            });
                        }
                    }
                }
                if resp.close_all {
                    for index in (0..tab_state.tabs.len()).rev() {
                        popout_tab_close_requests.push(TabCloseRequest {
                            pane_id: pane_id.clone(),
                            tab_index: index,
                        });
                    }
                }
            }

            let render_ctx = PaneRenderContext {
                record,
                egui_id: pane_egui_id,
            };
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(("popout-body", node_id))
                    .max_rect(body_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            child.set_clip_rect(body_rect);
            // Background pane hit target must be registered before the factory's controls/context
            // menus so it cannot shadow their pointer responses in the detached viewport.
            child.interact(body_rect, pane_egui_id, egui::Sense::hover());
            if !closed {
                factory.render(&mut child, &render_ctx);
            }
            // Live AccessKit pane node in the pop-out's own tree, addressed by the SAME author_id as
            // when docked, so out-of-process steering finds the pane regardless of host window.
            accessibility::emit_pane_node(ui.ctx(), pane_egui_id, pane_id.as_ref(), role, &label);
        });
    }

    fn dispatch_popout_undo_shortcuts(
        ctx: &egui::Context,
        pane_id: &PaneId,
        cross_only: bool,
    ) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        if crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.set_undo_focus_owner(pane_id.clone(), cross_only);
            bus.register_undo_commands();
        })
        .is_none()
        {
            return false;
        }
        let mut dispatched = false;
        for command in [
            crate::interop::CMD_UNDO_CROSS_PANE,
            crate::interop::CMD_UNDO,
            crate::interop::CMD_REDO,
        ] {
            if crate::interop::InteractionBus::dispatch_registered_shortcut_from_input(
                ctx, &bus, command,
            ) == Some(true)
            {
                dispatched = true;
                ctx.request_repaint();
            }
        }
        dispatched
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

struct PendingEngineProfileResponse {
    mutation: bool,
    token: crate::settings_dialog::EngineProfileUiToken,
    workspace_id: String,
    account: Arc<crate::local_account::AuthenticatedContext>,
    cell: crate::backend_client::EngineProfileRegistryCell,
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
