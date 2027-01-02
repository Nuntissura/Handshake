//! Typed pane registry (WP-KERNEL-011 MT-005).
//!
//! The central authority for every pane in the native Handshake work surface. All later C2 MTs
//! (splits MT-006, tabs MT-007, pop-out MT-008, persistence MT-009) read and write this registry
//! rather than inventing their own pane state. Keeping a single source of truth is what lets the
//! layout serialize (MT-009) and lets concurrent agent + operator activity converge on one set of
//! pane records (MT-028) instead of fragmenting.
//!
//! Design choices pinned by the MT-005 contract and the MT-001 toolkit spike verdict:
//! - `PaneId = Arc<str>`: stable kebab-case keys, cheap to clone across the hot render path.
//! - `BTreeMap` keys: stable alphabetical iteration order so layout snapshots and AccessKit trees
//!   are deterministic frame-to-frame and run-to-run.
//! - AccessKit `NodeId`s come from a monotonic `u64` counter owned by the registry, NOT a frame
//!   counter. Frame-counter ids would change every repaint and break out-of-process steering
//!   (RISK-1 / CONTROL-1). The `author_id` on each node is the kebab-case `pane_id` string so a
//!   model can match a pane by a stable, human-meaningful identifier.
//! - `accesskit` is reached through egui's re-export (`egui::accesskit`); the native crate adds no
//!   direct accesskit dependency (it is already a transitive dep at the spike-pinned 0.21.1).

use std::collections::BTreeMap;
use std::sync::Arc;

pub use handshake_app_state_navigation::pane::*;

use egui::accesskit;

/// Central registry of every pane plus its stable AccessKit node id. Iteration order is stable
/// (alphabetical by `pane_id`) because the backing map is a `BTreeMap`.
#[derive(Debug)]
pub struct PaneRegistry {
    records: BTreeMap<PaneId, PaneRecord>,
    /// AccessKit node ids keyed by pane id, for out-of-process model visibility/steering.
    accesskit_ids: BTreeMap<PaneId, accesskit::NodeId>,
    /// Monotonic source of AccessKit node ids. Starts at 100 so pane ids never collide with the
    /// low fixed ids hand-assigned to chrome widgets (e.g. the theme toggle at id 10 in `app.rs`).
    /// Incremented on every `insert`; never reuses a value within a registry's lifetime.
    next_accesskit_id: u64,
}

impl PaneRegistry {
    /// AccessKit node id allocation starts here so pane ids stay clear of the small hand-assigned
    /// chrome ids (theme toggle = 10).
    const ACCESSKIT_ID_BASE: u64 = 100;

    pub fn new() -> Self {
        Self {
            records: BTreeMap::new(),
            accesskit_ids: BTreeMap::new(),
            next_accesskit_id: Self::ACCESSKIT_ID_BASE,
        }
    }
}

impl Default for PaneRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PaneRegistry {
    /// Insert (or replace) a pane record and assign it a fresh, stable AccessKit node id from the
    /// monotonic counter. Re-inserting an existing `pane_id` keeps the already-assigned node id so
    /// a model that targeted the pane does not lose its handle across an in-place update.
    pub fn insert(&mut self, record: PaneRecord) {
        let pane_id = record.pane_id.clone();
        if !self.accesskit_ids.contains_key(&pane_id) {
            let node_id = accesskit::NodeId(self.next_accesskit_id);
            self.next_accesskit_id += 1;
            self.accesskit_ids.insert(pane_id.clone(), node_id);
        }
        self.records.insert(pane_id, record);
    }

    pub fn get(&self, id: &PaneId) -> Option<&PaneRecord> {
        self.records.get(id)
    }

    pub fn get_mut(&mut self, id: &PaneId) -> Option<&mut PaneRecord> {
        self.records.get_mut(id)
    }

    /// Remove a pane and its AccessKit id. Returns the removed record if it existed.
    pub fn remove(&mut self, id: &PaneId) -> Option<PaneRecord> {
        self.accesskit_ids.remove(id);
        self.records.remove(id)
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Iterate panes in stable alphabetical-by-id order.
    pub fn iter(&self) -> impl Iterator<Item = (&PaneId, &PaneRecord)> {
        self.records.iter()
    }

    /// Pane ids in stable alphabetical order.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        self.records.keys().cloned().collect()
    }

    pub fn accesskit_id(&self, pane_id: &PaneId) -> Option<accesskit::NodeId> {
        self.accesskit_ids.get(pane_id).copied()
    }

    /// Build the AccessKit node for a pane: `Role::Group` (or the factory's role) carrying the
    /// pane's label and, critically, an `author_id` equal to the kebab-case `pane_id` so an
    /// out-of-process client can match the pane by a stable identifier (RISK-1 / CONTROL-1). The
    /// id is the registry-assigned monotonic `NodeId`.
    ///
    /// Returns `None` if the pane has no record or no assigned node id.
    pub fn build_accesskit_node(
        &self,
        pane_id: &PaneId,
        role: accesskit::Role,
    ) -> Option<(accesskit::NodeId, accesskit::Node)> {
        let record = self.records.get(pane_id)?;
        let node_id = self.accesskit_id(pane_id)?;
        let mut node = accesskit::Node::new(role);
        node.set_label(record.pane_type.label());
        // author_id is the stable, model-meaningful match key for out-of-process steering.
        node.set_author_id(pane_id.as_ref().to_owned());
        Some((node_id, node))
    }
}

/// WP-KERNEL-012 MT-056 REMEDIATION (E2 — outline/TOC): the stable pane id under which the rich-editor
/// Outline pane ([`crate::rich_editor::outline_panel::OutlinePanel`]) docks in the shell. A fixed dotted
/// key (NOT a per-instance `pane-a`-style id) so the shell can `dock`/`show` the pane and a swarm agent
/// can address it deterministically. The pane is a Notes-adjacent knowledge surface, so its record uses
/// the existing `PaneType::Placeholder("Outline")` key (the established side-pane keying — no new
/// `PaneType` variant is forked); the STABLE ADDRESS is this pane id string plus the panel's own AccessKit
/// container id `rich-editor-outline`.
pub const OUTLINE_PANE_ID: &str = "rich.outline";

/// Register the WP-KERNEL-012 MT-056 Outline pane into `registry` under the stable [`OUTLINE_PANE_ID`]
/// (`"rich.outline"`), bound to the active `document_id` content (the document whose headings are
/// outlined) for `project_id`. Re-registering keeps the already-assigned AccessKit node id (see
/// [`PaneRegistry::insert`]), so an agent that targeted the pane does not lose its handle when the active
/// document changes. Returns the pane id for convenience.
pub fn register_outline_pane(
    registry: &mut PaneRegistry,
    project_id: impl Into<String>,
    document_id: Option<String>,
) -> PaneId {
    let pane_id: PaneId = Arc::from(OUTLINE_PANE_ID);
    registry.insert(PaneRecord::new(
        pane_id.clone(),
        PaneType::Placeholder("Outline".to_owned()),
        project_id,
        document_id,
        LockState::Unlocked,
        DirtyState::Clean,
        PaneAuthority::System,
    ));
    pane_id
}

/// Context handed to a `PaneFactory::render`. Carries the egui id base for the pane and the project
/// id; a real `BackendClient` handle will be threaded through here once concrete surfaces are built
/// (MT-006+). Kept as an explicit struct now so adding the backend handle later is a field add, not
/// a signature break across every factory.
pub struct PaneRenderContext<'a> {
    /// The pane being rendered. Factories read its type/content/lock state.
    pub record: &'a PaneRecord,
    /// Stable egui id base for this pane, derived from its AccessKit node id, so any interactive
    /// child widgets a factory builds can derive their own stable ids from it.
    pub egui_id: egui::Id,
}

/// A renderer for one `PaneType`. The host widget owns no factories; it borrows `&dyn PaneFactory`
/// references at render time so factory ownership stays in `HandshakeApp`.
pub trait PaneFactory: Send + Sync {
    /// Which surface this factory renders. Used to route a record to its factory.
    fn pane_type(&self) -> PaneType;

    /// Render the pane body into `ui`. Must never panic on any valid record.
    fn render(&self, ui: &mut egui::Ui, ctx: &PaneRenderContext);

    /// Discard factory-owned state for panes that no longer mount this factory.
    fn retain_pane_state(&self, _is_mounted: &dyn Fn(&PaneId) -> bool) {}

    /// The AccessKit role for this pane's container node. Defaults to `Group`.
    fn accesskit_role(&self) -> accesskit::Role {
        accesskit::Role::Group
    }
}

/// Fallback factory for every surface not yet built in this WP. Renders a centered label with the
/// pane type and id so the pane is visibly present (and never blank/panicking) until a real factory
/// replaces it. Registered for every `PaneType` variant at startup (RISK-3 / CONTROL-3).
#[derive(Debug, Default)]
pub struct PlaceholderPaneFactory {
    pane_type: PaneType,
}

impl PlaceholderPaneFactory {
    pub fn new(pane_type: PaneType) -> Self {
        Self { pane_type }
    }
}

impl PaneFactory for PlaceholderPaneFactory {
    fn pane_type(&self) -> PaneType {
        self.pane_type.clone()
    }

    fn render(&self, ui: &mut egui::Ui, ctx: &PaneRenderContext) {
        ui.vertical_centered(|ui| {
            ui.add_space(8.0);
            ui.label(ctx.record.pane_type.label());
            if self.pane_type == PaneType::LoomBlock {
                ui.label("This item is not a note and cannot be shown as a page yet.");
            } else {
                ui.label("This page has no content in this version yet.");
            }
            // WP-KERNEL-012 MT-080 REMEDIATION (honest surfaces): show the CONTENT the pane was opened
            // on (e.g. a quick-switcher `WP:{id}` / `MT:{id}` hit or a Loom block id) so a navigation
            // that lands on a not-yet-built surface visibly carries its target instead of silently
            // ignoring it (the audited "WP/MT id ignored" drift class).
            if let Some(content_id) = ctx.record.content_id.as_deref() {
                if !content_id.trim().is_empty() {
                    if self.pane_type == PaneType::FlightRecorder {
                        ui.label("Process ownership target");
                        let response = ui.monospace(content_id);
                        ui.ctx().accesskit_node_builder(response.id, |node| {
                            node.set_author_id(format!(
                                "flight-recorder.{}.process-ownership-target",
                                ctx.record.pane_id
                            ));
                        });
                    } else {
                        ui.small(content_id);
                    }
                }
            }
        });
    }
}

/// Renders every registered pane through its matching factory. Stateless: it borrows the registry
/// and a factory lookup at `show` time and owns nothing, so it is safe to construct per frame.
pub struct PaneHostWidget;

impl PaneHostWidget {
    /// Render all panes (stable order). `factory_for` returns the factory to use for a given
    /// pane type; callers wire it to their `HashMap<PaneType, Box<dyn PaneFactory>>`, falling back
    /// to a placeholder factory for any type with no dedicated entry. Each pane is wrapped in an
    /// egui scope with a stable id derived from its AccessKit node id so child widget ids are
    /// stable across frames.
    pub fn show<'f, F>(ui: &mut egui::Ui, registry: &PaneRegistry, mut factory_for: F)
    where
        F: FnMut(&PaneType) -> &'f dyn PaneFactory,
    {
        Self::show_with_accesskit(ui, registry, &mut factory_for, |_, _, _, _, _| {});
    }

    /// Like [`show`](Self::show) but also invokes `emit_accesskit` once per pane so the caller can
    /// push a LIVE AccessKit node into the frame's accessibility tree (MT-025). The callback runs
    /// inside the pane's own egui scope, after the pane's stable `egui_id` has been registered in
    /// egui's interaction/parent map, so a node emitted at that id attaches under the correct
    /// accessibility parent rather than floating at the root.
    ///
    /// `emit_accesskit` receives:
    /// - the `egui::Context` (for `accesskit_node_builder`),
    /// - the pane's stable `egui::Id` (== `PaneRenderContext::egui_id`),
    /// - the pane's kebab-case `author_id` string,
    /// - the factory's `accesskit_role()`,
    /// - the pane's `PaneType::label()`.
    ///
    /// Splitting emission out as a callback keeps `pane_registry` free of any dependency on the
    /// `accessibility` module (the app wires them together), so the registry stays a pure data +
    /// layout surface.
    pub fn show_with_accesskit<'f, F, A>(
        ui: &mut egui::Ui,
        registry: &PaneRegistry,
        mut factory_for: F,
        mut emit_accesskit: A,
    ) where
        F: FnMut(&PaneType) -> &'f dyn PaneFactory,
        A: FnMut(&egui::Context, egui::Id, &str, accesskit::Role, &str),
    {
        for (pane_id, record) in registry.iter() {
            let node_id = registry
                .accesskit_id(pane_id)
                .map(|n| n.0)
                // A pane is always assigned a node id at insert; if a custom id override left it
                // unset, fall back to a hash of the pane id rather than panic in the render path.
                .unwrap_or_else(|| hash_pane_id(pane_id));
            // from_high_entropy_bits (NOT Id::new, which hashes its argument) so the LIVE AccessKit
            // NodeId equals the registry node_id (100..103) — the same convention chrome (10/20/21)
            // and the theme toggle (10) use. This makes the DECLARED_IDENTITIES collision space
            // reflect the REAL live tree rather than an unused 100..103 space. Safe for fixed ids:
            // a single fixed id per pane cannot self-collide; entropy only affects child IdMap
            // distribution. (Custom-override fallback ids from hash_pane_id are already high-entropy.)
            let egui_id = unsafe { egui::Id::from_high_entropy_bits(node_id) };
            let factory = factory_for(&record.pane_type);
            let role = factory.accesskit_role();
            let label = record.pane_type.label();
            let ctx = PaneRenderContext { record, egui_id };
            // Render the pane inside a scope so its body has a stable id namespace.
            let scope = ui.scope_builder(egui::UiBuilder::new().id_salt(node_id), |ui| {
                factory.render(ui, &ctx);
                // Register the pane's stable egui_id in the interaction/parent map on the pane's
                // content rect, so the live AccessKit node attaches under this scope rather than the
                // tree root. Sense::hover() keeps the pane container non-interactive (a model
                // steers child widgets, not the container itself).
                let rect = ui.min_rect();
                ui.interact(rect, egui_id, egui::Sense::hover());
            });
            // Emit the live node now that egui_id is in the parent map for this frame.
            emit_accesskit(ui.ctx(), egui_id, pane_id.as_ref(), role, &label);
            let _ = scope;
        }
    }
}

/// Stable fallback id derived from the pane id string. Only used if a pane somehow lacks a
/// registry-assigned AccessKit id; deterministic so it is still stable across frames.
fn hash_pane_id(pane_id: &PaneId) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    pane_id.as_ref().hash(&mut hasher);
    hasher.finish()
}
