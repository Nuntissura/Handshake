//! The window a snapshot was presented in (AC215-3). A host that owns its windows states their geometry here; the
//! viewport a snapshot records comes from it and never from a declared size.

use crate::tree::{
    collect_ui_tree_snapshot_with_viewport, SnapshotViewport, UiTreeNode, UiTreeSnapshot, ViewportSource,
};
pub use author_ids::AuthorIdError;

/// Apply the host's author-id rule to one window's composed tree: two nodes with one address, or an id the rule
/// refuses, make the tree unpublishable (AC215-7).
pub fn check_author_ids(snapshot: &UiTreeSnapshot) -> Result<(), AuthorIdError> {
    check_ids(snapshot.iter_nodes().filter_map(|node| node.author_id.as_deref()))
}

/// Check the complete presentation before the model's bounded snapshot is projected.
pub fn check_presented_ids(update: &accesskit::TreeUpdate) -> Result<(), AuthorIdError> {
    check_ids(update.nodes.iter().filter_map(|(_, node)| node.author_id()))
}

fn check_ids<'a>(ids: impl Iterator<Item = &'a str>) -> Result<(), AuthorIdError> {
    let mut composed = author_ids::ComposedIds::new();
    for author_id in ids {
        composed.insert(author_id)?;
    }
    Ok(())
}

/// Native adds completion observers after building the bounded tree. Count those once, alongside
/// the original nodes (including any outside the snapshot), without changing the serialized tree.
pub fn presented_duplicates(
    update: &accesskit::TreeUpdate,
    appended: &[UiTreeNode],
) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::HashMap::new();
    for id in update.nodes.iter().filter_map(|(_, node)| node.author_id())
        .chain(appended.iter().filter_map(|node| node.author_id.as_deref()))
    {
        *counts.entry(id).or_insert(0usize) += 1;
    }
    counts.into_iter().filter(|(_, count)| *count > 1)
        .map(|(id, count)| (id.to_owned(), count)).collect()
}

/// Every author id that more than one node of the tree carries.
pub fn duplicate_author_ids(snapshot: &UiTreeSnapshot) -> std::collections::BTreeSet<String> {
    let mut seen = std::collections::HashSet::new();
    snapshot
        .iter_nodes()
        .filter_map(|node| node.author_id.as_deref())
        .filter(|author_id| !seen.insert(*author_id))
        .map(str::to_owned)
        .collect()
}

/// A window's client area as it is drawn now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowGeometry {
    /// Width in physical pixels.
    pub physical_width: u32,
    /// Height in physical pixels.
    pub physical_height: u32,
    /// Physical pixels per logical pixel.
    pub scale: f64,
}

impl WindowGeometry {
    /// A window that has an area to draw: a minimized or zero-sized one has none.
    pub fn is_drawable(&self) -> bool {
        self.physical_width > 0 && self.physical_height > 0 && self.scale.is_finite() && self.scale > 0.0
    }

    /// Width and height in logical pixels, the space node bounds are in.
    pub fn logical_size(&self) -> (f32, f32) {
        let scale = if self.scale.is_finite() && self.scale > 0.0 { self.scale } else { 1.0 };
        (
            (f64::from(self.physical_width) / scale) as f32,
            (f64::from(self.physical_height) / scale) as f32,
        )
    }

    /// The viewport of a snapshot of this window.
    pub fn viewport(&self) -> SnapshotViewport {
        let (w, h) = self.logical_size();
        SnapshotViewport { x: 0.0, y: 0.0, w, h, source: ViewportSource::LiveWindow }
    }
}

/// Whether a window has shown anything a model may act on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FrameState {
    /// The window exists and nothing of it has been presented: there is no tree to read or act on.
    NoFrameYet,
    /// The newest presented frame.
    Presented {
        /// Counts the frames presented in this window.
        frame: u64,
        /// The window as that frame was drawn.
        geometry: WindowGeometry,
    },
}

/// The snapshot of the tree a host presented in a drawable window. `None` when the window has no area: nothing was
/// presented, so there is nothing to publish.
pub fn presented_snapshot(update: &accesskit::TreeUpdate, geometry: WindowGeometry) -> Option<UiTreeSnapshot> {
    geometry
        .is_drawable()
        .then(|| collect_ui_tree_snapshot_with_viewport(update, Some(geometry.viewport())))
}

/// What a snapshot slot holds before the first presented frame: one `Window` root, no widgets and no viewport.
pub fn empty_snapshot() -> UiTreeSnapshot {
    UiTreeSnapshot {
        root: UiTreeNode {
            id: "node:root".to_owned(),
            author_id: None,
            node_id: 0,
            role: "Window".to_owned(),
            label: None,
            value: None,
            disabled: false,
            actions: Vec::new(),
            bounds: None,
            children: Vec::new(),
        },
        captured_at_utc: "0.000000000Z".to_owned(),
        widget_count: 1,
        // Nothing has been laid out yet, so there is no coordinate space to declare.
        viewport: None,
    }
}
