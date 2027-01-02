//! What a pane is: its key, the kind of page it shows and its record.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Stable, kebab-case pane key (e.g. `"pane-a"`). `Arc<str>` so registry keys and lookups clone
/// cheaply without per-frame `String` allocations (RISK-4 / CONTROL-4).
pub type PaneId = Arc<str>;

/// The kind of surface a pane hosts. Ported from the React `PaneTabId` union in
/// `app/src/App.tsx`; surfaces not yet built in this WP render through `PlaceholderPaneFactory`.
/// `Placeholder(String)` carries a free-form label for future surfaces that have no dedicated
/// variant yet, so an unknown surface degrades to a labeled placeholder instead of a panic
/// (RISK-3 / CONTROL-3).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaneType {
    Workspace,
    LoomDailyJournal,
    /// WP-KERNEL-012 MT-067: content-addressed CalendarEvent details destination.
    CalendarEvent,
    LoomBlock,
    LoomWikiPage,
    AtelierEditor,
    KernelDcc,
    InferenceLab,
    ModelRuntime,
    Swarm,
    SwarmLaneDiagnostics,
    Problems,
    Jobs,
    Timeline,
    UserManual,
    CodeSymbol,
    SourceControl,
    FlightRecorder,
    VisualDebugger,
    /// WP-KERNEL-012 MT-028: the native LoomSearchV2 hybrid-search surface (E4 Search).
    LoomSearchV2,
    /// WP-KERNEL-012 MT-029: the native Find-in-Files + Replace-in-Files surface (E4 Search).
    FindInFiles,
    /// WP-KERNEL-012 MT-098: native Runtime Chat pane beside the editor work surface.
    RuntimeChat,
    /// WP-1 MT-012: operator chat/launch work-surface (model+worktree picker,
    /// prompt input, launch through spawn_session, captured transcript).
    OperatorChatLaunch,
    /// WP-1: live orchestration debug console — tails the backend SSE console
    /// (`GET /wp1/diagnostics/console/stream`) and renders entries live.
    Wp1OrchestrationConsole,
    /// A surface with no dedicated variant yet; the carried string is the display label.
    Placeholder(String),
}

impl Default for PaneType {
    fn default() -> Self {
        PaneType::Placeholder("placeholder".to_owned())
    }
}

impl PaneType {
    /// Stable human/model-readable label for the surface. Used by the placeholder factory and by
    /// AccessKit so a model can read what a pane is.
    pub fn label(&self) -> String {
        match self {
            PaneType::Workspace => "Workspace".to_owned(),
            PaneType::LoomDailyJournal => "Loom Daily Journal".to_owned(),
            PaneType::CalendarEvent => "Calendar Event".to_owned(),
            PaneType::LoomBlock => "Loom Block".to_owned(),
            PaneType::LoomWikiPage => "Loom Wiki Page".to_owned(),
            PaneType::AtelierEditor => "Atelier Editor".to_owned(),
            PaneType::KernelDcc => "Kernel DCC".to_owned(),
            PaneType::InferenceLab => "Inference Lab".to_owned(),
            PaneType::ModelRuntime => "Model Runtime".to_owned(),
            PaneType::Swarm => "Swarm".to_owned(),
            PaneType::SwarmLaneDiagnostics => "Swarm Lane Diagnostics".to_owned(),
            PaneType::Problems => "Problems".to_owned(),
            PaneType::Jobs => "Jobs".to_owned(),
            PaneType::Timeline => "Timeline".to_owned(),
            PaneType::UserManual => "User Manual".to_owned(),
            PaneType::CodeSymbol => "Code Symbol".to_owned(),
            PaneType::SourceControl => "Source Control".to_owned(),
            PaneType::FlightRecorder => "Flight Recorder".to_owned(),
            PaneType::VisualDebugger => "Visual Debugger".to_owned(),
            PaneType::LoomSearchV2 => "Notes Search".to_owned(),
            PaneType::FindInFiles => "Find in Files".to_owned(),
            PaneType::RuntimeChat => "Chat".to_owned(),
            PaneType::OperatorChatLaunch => "Operator Chat / Launch".to_owned(),
            PaneType::Wp1OrchestrationConsole => "WP-1 Orchestration Console".to_owned(),
            PaneType::Placeholder(name) => name.clone(),
        }
    }

    /// The TAB label for this surface — the React `TAB_LABEL_BY_ID` mapping (`app/src/App.tsx`).
    /// Deliberately distinct from [`PaneType::label`]: tabs use the SHORT React tab labels
    /// (e.g. `Journal`, `Atelier`) where the pane container uses the longer descriptive
    /// label (`Loom Daily Journal`, `Atelier Editor`). MT-007's tab bar renders the
    /// tab label; the pane AccessKit container keeps using `label()`. Returns a `&'static str` so the
    /// non-placeholder variants are zero-allocation.
    pub fn default_label(&self) -> &str {
        match self {
            PaneType::Workspace => "Workspace",
            PaneType::FlightRecorder => "Flight Recorder",
            PaneType::KernelDcc => "Kernel DCC",
            PaneType::InferenceLab => "Inference Lab",
            PaneType::ModelRuntime => "Model Runtime",
            PaneType::Swarm => "Swarm",
            PaneType::SwarmLaneDiagnostics => "Lane Diagnostics",
            PaneType::Problems => "Problems",
            PaneType::Jobs => "Jobs",
            PaneType::Timeline => "Timeline",
            PaneType::UserManual => "User Manual",
            PaneType::CodeSymbol => "Code Symbol",
            PaneType::SourceControl => "Source Control",
            PaneType::LoomDailyJournal => "Journal",
            PaneType::CalendarEvent => "Calendar Event",
            PaneType::LoomBlock => "Loom Block",
            PaneType::LoomWikiPage => "Wiki Page",
            PaneType::AtelierEditor => "Atelier",
            PaneType::VisualDebugger => "Visual Debugger",
            PaneType::LoomSearchV2 => "Notes Search",
            PaneType::FindInFiles => "Find in Files",
            PaneType::RuntimeChat => "Chat",
            PaneType::OperatorChatLaunch => "Operator Chat",
            PaneType::Wp1OrchestrationConsole => "Console",
            PaneType::Placeholder(name) => name.as_str(),
        }
    }
}

/// Whether a pane is locked against edits. Ports the React `locked` boolean as an explicit enum so
/// the state cannot be accidentally truthy/falsy at a call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockState {
    Unlocked,
    Locked,
}

impl LockState {
    pub fn turned(self) -> Self {
        match self {
            Self::Locked => Self::Unlocked,
            Self::Unlocked => Self::Locked,
        }
    }
}

/// Whether a pane has unsaved changes. Added by this MT (no React equivalent yet) so later MTs can
/// gate close/pop-out on unsaved work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DirtyState {
    Clean,
    Dirty,
}

/// Who last modified this pane record. Lets swarm/operator co-work attribute pane changes
/// (HBR-SWARM). `Agent(String)` carries the agent/session identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneAuthority {
    Human,
    Agent(String),
    System,
}

/// One pane's authoritative record. `last_update` is in-memory only and excluded from serde so the
/// struct round-trips cleanly; persisted layout snapshots (MT-009) carry a separate
/// `chrono::DateTime<Utc>` field rather than conflating wall-clock time with `Instant`
/// (RISK-2 / CONTROL-2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneRecord {
    pub pane_id: PaneId,
    pub pane_type: PaneType,
    /// Workspace/project identifier this pane belongs to.
    pub project_id: String,
    /// The content this pane shows (document_id / canvas_id / block_id, etc.), when applicable.
    pub content_id: Option<String>,
    pub lock_state: LockState,
    pub dirty: DirtyState,
    pub authority: PaneAuthority,
    /// In-memory last-touch marker; never serialized (see struct docs).
    #[serde(skip, default = "PaneRecord::now")]
    pub last_update: std::time::Instant,
}

impl PaneRecord {
    fn now() -> std::time::Instant {
        std::time::Instant::now()
    }

    /// Build a pane record with `last_update` set to now. Keeps the common construction path from
    /// repeating the `Instant::now()` boilerplate.
    pub fn new(
        pane_id: PaneId,
        pane_type: PaneType,
        project_id: impl Into<String>,
        content_id: Option<String>,
        lock_state: LockState,
        dirty: DirtyState,
        authority: PaneAuthority,
    ) -> Self {
        Self {
            pane_id,
            pane_type,
            project_id: project_id.into(),
            content_id,
            lock_state,
            dirty,
            authority,
            last_update: Self::now(),
        }
    }
}
