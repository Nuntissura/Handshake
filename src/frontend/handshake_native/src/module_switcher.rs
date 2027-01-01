//! The MODULE model of the native work surface (WP-KERNEL-011 MT-012).
//!
//! ## What this provides
//!
//! The six modules `MAIN`, `CKC`, `INGEST`, `STAGE`, `LAB`, `STUDIO`. The WINDOW menu
//! ([`crate::top_menu_bar`]) lists them, `CKC` as CastKit inside ATELIER ([`ATELIER_SUB_MODULES`]).
//! Choosing one switches the active MODULE on the currently active pane: it rewrites that pane's tab
//! list to the module's tabs that are not open yet, then the pane's open tabs as they are, and activates the
//! module's start tab ([`ModuleId::start_tab`]).
//!
//! This is the C3 navigation MODULE layer. It is DISTINCT from:
//! - the project (workspace) tabs ([`crate::project_tabs`], MT-011), which switch whole projects, and
//! - the per-pane document tab bar ([`crate::tab_bar`], MT-007), which switches documents inside a pane.
//!
//! ## Faithful port of the React module model
//!
//! [`ModuleId`] mirrors the React `ModuleId` union (`app/src/App.tsx` line 77) and serializes to the
//! exact uppercase strings (`"MAIN"`, `"CKC"`, …) used by the workbench layout persistence schema.
//! [`MODULE_DEFINITIONS`] is a compile-time const array that ports the React `MODULE_DEFINITIONS` const
//! (`app/src/App.tsx` lines 197-267) verbatim — same six modules, same tab lists, same default tabs —
//! so a snapshot test can prove the native definitions never drift from the React source. The tab ids
//! map onto the existing [`PaneType`] enum (itself the Rust port of the React `PaneTabId` union), so the
//! switcher reuses the one tab-identity vocabulary the rest of the shell already shares.
//!
//! ## Stable AccessKit ids (out-of-process steering)
//!
//! Each module is a `Role::MenuItem` node of the open WINDOW menu with an `author_id` equal to its
//! `data_id` (e.g. `module-main`), the same stable key the React `data-stable-id` attribute used. The
//! `data_id` is also its command id in the command palette, so a model needs no open menu.

use crate::pane_registry::PaneType;
use crate::tab_bar::TabState;

/// The work-surface MODULE a pane is showing. Ported from the React `ModuleId` union
/// (`app/src/App.tsx` line 77). Serializes to the uppercase string the workbench layout persistence
/// schema uses (`"MAIN"`, `"CKC"`, `"INGEST"`, `"STAGE"`, `"LAB"`, `"STUDIO"`) via [`ModuleId::as_str`]
/// / [`ModuleId::parse`] so the persisted `active_module` field matches the React blob exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModuleId {
    Main,
    Ckc,
    Ingest,
    Stage,
    Lab,
    Studio,
}

impl ModuleId {
    /// The uppercase serialization string for this module (the React `ModuleId` value + the
    /// `active_module` layout-persistence string).
    pub fn as_str(self) -> &'static str {
        match self {
            ModuleId::Main => "MAIN",
            ModuleId::Ckc => "CKC",
            ModuleId::Ingest => "INGEST",
            ModuleId::Stage => "STAGE",
            ModuleId::Lab => "LAB",
            ModuleId::Studio => "STUDIO",
        }
    }

    /// Parse a serialized module string back into a [`ModuleId`]. Returns `None` for an unknown string
    /// so a corrupt/foreign layout blob falls back to the default module rather than panicking.
    ///
    /// Named `parse` (not `from_str`) deliberately: this returns `Option<Self>` (a missing-value
    /// signal, not a typed error), so it is NOT the `std::str::FromStr` contract. Using the inherent
    /// name `from_str` would shadow the std trait method and trips `clippy::should_implement_trait`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "MAIN" => Some(ModuleId::Main),
            "CKC" => Some(ModuleId::Ckc),
            "INGEST" => Some(ModuleId::Ingest),
            "STAGE" => Some(ModuleId::Stage),
            "LAB" => Some(ModuleId::Lab),
            "STUDIO" => Some(ModuleId::Studio),
            _ => None,
        }
    }

    /// The module whose menu item and command have this id (`module-main`, …).
    pub fn from_data_id(data_id: &str) -> Option<Self> {
        MODULE_DEFINITIONS
            .iter()
            .find(|def| def.data_id == data_id)
            .map(|def| def.id)
    }

    /// The name a person reads for this module.
    pub fn menu_label(self) -> &'static str {
        ATELIER_SUB_MODULES
            .iter()
            .find(|(module, _)| *module == self)
            .map_or(self.definition().label, |(_, label)| *label)
    }

    /// The tab a switch to this module opens. The default tabs of MAIN, STAGE and LAB have no content yet, so these open
    /// on their first tab that has; take the arm out when the page is built. MAIN passes over the Journal, which
    /// creates the note of the day when it opens.
    pub fn start_tab(self) -> PaneType {
        match self {
            ModuleId::Main => PaneType::LoomWikiPage,
            ModuleId::Stage => PaneType::FlightRecorder,
            ModuleId::Lab => PaneType::ModelRuntime,
            _ => self.definition().default_tab.clone(),
        }
    }

    /// This module's definition (label, data_id, tab list, default tab) from [`MODULE_DEFINITIONS`].
    pub fn definition(self) -> &'static ModuleDefinition {
        MODULE_DEFINITIONS
            .iter()
            .find(|def| def.id == self)
            // Safe: MODULE_DEFINITIONS is a const that contains every ModuleId variant, proven by the
            // `every_module_id_has_a_definition` unit test.
            .expect("MODULE_DEFINITIONS contains every ModuleId variant")
    }
}

// ModuleId serializes/deserializes as its uppercase string so the persisted `active_module` field is
// the exact React value (`"MAIN"`, …), not a Rust-enum JSON object. Hand-written rather than derived so
// the wire form is the string, matching the React workbench layout schema.
impl serde::Serialize for ModuleId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for ModuleId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        ModuleId::parse(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown module id '{s}'")))
    }
}

/// One module's compile-time definition: its id, header label, stable `data_id` (the AccessKit
/// author_id), the canonical tab set it opens, and the tab it activates by default. Ported verbatim
/// from the React `MODULE_DEFINITIONS` const objects (`app/src/App.tsx` lines 197-267).
///
/// Not `Copy`: [`PaneType`] carries a `Placeholder(String)` variant so it is not `Copy`, and
/// `default_tab` is a `PaneType`. Definitions are only ever borrowed (`MODULE_DEFINITIONS` is a const
/// and [`ModuleId::definition`] returns a `&'static`), so `Copy` is unnecessary.
#[derive(Debug, Clone)]
pub struct ModuleDefinition {
    /// The module identity.
    pub id: ModuleId,
    /// The label (uppercase, same as the React `label`). Read by a person: [`ModuleId::menu_label`].
    pub label: &'static str,
    /// The stable kebab-case id (`module-main`, …) used as the AccessKit author_id — the React
    /// `data-stable-id` value adopted verbatim.
    pub data_id: &'static str,
    /// The canonical tab set this module opens on the active pane, in display order. Each entry is a
    /// [`PaneType`] (the Rust port of the React `PaneTabId`).
    pub tabs: &'static [PaneType],
    /// The tab activated when this module is selected (always the first effective tab after dedup).
    pub default_tab: PaneType,
}

/// Every work-surface module, in display order. A const array (NOT config-loaded) so the
/// snapshot test can prove completeness + non-drift at compile time, mirroring the React
/// `MODULE_DEFINITIONS` const (`app/src/App.tsx` lines 197-267) exactly.
pub const MODULE_DEFINITIONS: [ModuleDefinition; 6] = [
    ModuleDefinition {
        id: ModuleId::Main,
        label: "MAIN",
        data_id: "module-main",
        tabs: &[
            PaneType::Workspace,
            PaneType::LoomDailyJournal,
            PaneType::LoomBlock,
            PaneType::LoomWikiPage,
            PaneType::UserManual,
            PaneType::Problems,
            PaneType::Jobs,
            PaneType::Timeline,
        ],
        default_tab: PaneType::Workspace,
    },
    ModuleDefinition {
        id: ModuleId::Ckc,
        label: "CKC",
        data_id: "module-ckc",
        tabs: &[
            PaneType::AtelierEditor,
            PaneType::KernelDcc,
            PaneType::CodeSymbol,
            PaneType::SourceControl,
            PaneType::LoomDailyJournal,
            PaneType::LoomBlock,
            PaneType::LoomWikiPage,
            PaneType::UserManual,
            PaneType::Problems,
            PaneType::Jobs,
            PaneType::Timeline,
        ],
        default_tab: PaneType::AtelierEditor,
    },
    ModuleDefinition {
        id: ModuleId::Ingest,
        label: "INGEST",
        data_id: "module-ingest",
        tabs: &[
            PaneType::MediaDownloader,
            PaneType::FontManager,
            PaneType::FlightRecorder,
            PaneType::VisualDebugger,
            PaneType::Problems,
        ],
        default_tab: PaneType::MediaDownloader,
    },
    ModuleDefinition {
        id: ModuleId::Stage,
        label: "STAGE",
        data_id: "module-stage",
        tabs: &[
            PaneType::FontManager,
            PaneType::InferenceLab,
            PaneType::VisualDebugger,
            PaneType::FlightRecorder,
            PaneType::Problems,
        ],
        default_tab: PaneType::FontManager,
    },
    ModuleDefinition {
        id: ModuleId::Lab,
        label: "LAB",
        data_id: "module-lab",
        tabs: &[
            PaneType::InferenceLab,
            PaneType::ModelRuntime,
            PaneType::Swarm,
            PaneType::SwarmLaneDiagnostics,
            PaneType::FontManager,
            PaneType::KernelDcc,
            PaneType::UserManual,
        ],
        default_tab: PaneType::InferenceLab,
    },
    ModuleDefinition {
        id: ModuleId::Studio,
        label: "STUDIO",
        data_id: "module-studio",
        tabs: &[
            PaneType::ModelRuntime,
            PaneType::Swarm,
            PaneType::SwarmLaneDiagnostics,
            PaneType::InferenceLab,
            PaneType::FontManager,
            PaneType::KernelDcc,
            PaneType::UserManual,
        ],
        default_tab: PaneType::ModelRuntime,
    },
];

/// The sub-modules of ATELIER with the name a person reads, in menu order. One entry adds one.
pub const ATELIER_SUB_MODULES: &[(ModuleId, &str)] = &[(ModuleId::Ckc, "CastKit")];

/// Whether `tab` is the page `page` of a module. Any open note or file counts as its page; a canvas does not, because
/// the same surface without content is CastKit.
pub fn is_module_page(tab: &TabState, page: &PaneType) -> bool {
    tab.pane_type == *page && (*page != PaneType::AtelierEditor || tab.content_id.is_none())
}

/// The tabs of a pane after switching to `module`: the pages of the module that are not open yet, then the open tabs
/// as they are, with their content, name, pin and unsaved mark, in their order.
pub fn module_tab_list(module: ModuleId, open_tabs: &[TabState]) -> Vec<TabState> {
    module
        .definition()
        .tabs
        .iter()
        .filter(|page| !open_tabs.iter().any(|tab| is_module_page(tab, page)))
        .cloned()
        .map(TabState::new)
        .chain(open_tabs.iter().cloned())
        .collect()
}

/// Which module the work surface shows. Switching goes through
/// [`crate::app::HandshakeApp::set_module`], which also changes the tabs of the active pane.
#[derive(Debug, Clone)]
pub struct ModuleSwitcher {
    active: ModuleId,
}

impl ModuleSwitcher {
    /// Build a switcher with the given active module.
    pub fn new(active: ModuleId) -> Self {
        Self { active }
    }

    /// The active module id.
    pub fn active(&self) -> ModuleId {
        self.active
    }

    /// Set the active module id (after a switch or a layout restore).
    pub fn set_active(&mut self, module: ModuleId) {
        self.active = module;
    }
}

/// The React kebab-case `PaneTabId` string for a [`PaneType`] — the inverse of the React
/// `TAB_LABEL_BY_ID` keys (`app/src/App.tsx` lines 175-195). Used by the `definitions_match_react`
/// snapshot test and by [`crate::app`] to serialize `active_module`-adjacent tab ids if needed. Kept a
/// free function (not a `PaneType` method) so it stays local to the module-switcher port and does not
/// widen the `PaneType` public surface owned by MT-005.
pub fn pane_type_tab_id(pane_type: &PaneType) -> &'static str {
    match pane_type {
        PaneType::Workspace => "workspace",
        PaneType::MediaDownloader => "media-downloader",
        PaneType::FontManager => "fonts",
        PaneType::FlightRecorder => "flight-recorder",
        PaneType::KernelDcc => "kernel-dcc",
        PaneType::InferenceLab => "inference-lab",
        PaneType::ModelRuntime => "model-runtime",
        PaneType::Swarm => "swarm",
        PaneType::SwarmLaneDiagnostics => "swarm-lane-diagnostics",
        PaneType::Problems => "problems",
        PaneType::Jobs => "jobs",
        PaneType::Timeline => "timeline",
        PaneType::UserManual => "user-manual",
        PaneType::CodeSymbol => "code-symbol",
        PaneType::SourceControl => "source-control",
        PaneType::LoomDailyJournal => "loom-daily-journal",
        PaneType::CalendarEvent => "calendar-event",
        PaneType::LoomBlock => "loom-block",
        PaneType::LoomWikiPage => "loom-wiki-page",
        PaneType::AtelierEditor => "atelier",
        PaneType::VisualDebugger => "visual-debugger",
        // WP-KERNEL-012 MT-028: the native LoomSearchV2 surface (no React PaneTabId — it is a
        // KERNEL-012 native addition, not part of the React MODULE_DEFINITIONS tab list).
        PaneType::LoomSearchV2 => "loom-search-v2",
        // WP-KERNEL-012 MT-029: the native Find-in-Files surface (a KERNEL-012 native addition, not
        // part of the React MODULE_DEFINITIONS tab list).
        PaneType::FindInFiles => "find-in-files",
        // WP-KERNEL-012 MT-098: Runtime Chat is a native addition, not part of the React tab list.
        PaneType::RuntimeChat => "runtime-chat",
        PaneType::OperatorChatLaunch => "operator-chat",
        PaneType::Wp1OrchestrationConsole => "wp1-orchestration-console",
        // Placeholder has no React PaneTabId; it is not part of any MODULE_DEFINITIONS tab list.
        PaneType::Placeholder(_) => "placeholder",
    }
}
