//! The tabs of one pane: their order, the one in front, and moving one to another pane.

use serde::{Deserialize, Serialize};

use crate::pane::{PaneId, PaneType};

/// The name of a note whose title is not known.
pub const UNTITLED_NOTE: &str = "Untitled note";

/// A single open tab within a pane region. Ported from the React `OpenDocumentTab`
/// (`app/src/App.tsx`): `documentId` is generalized to `content_id` so a tab can address any pane
/// content (document / block / canvas), and `pinned` / `dirty` carry over directly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabState {
    /// The surface this tab hosts. Drives the default label via [`PaneType::default_label`].
    pub pane_type: PaneType,
    /// The content this tab shows (document_id / block_id), when the surface has content. `None`
    /// for content-less surfaces (e.g. a Problems panel).
    pub content_id: Option<String>,
    /// Pinned tabs render first (see [`TabBarState::stabilize_pins`]) and cannot be closed.
    pub pinned: bool,
    /// Unsaved-state flag; shows the dirty-dot indicator.
    pub dirty: bool,
    /// Display-label override. `None` uses [`PaneType::default_label`].
    pub label_override: Option<String>,
}

impl TabState {
    /// Construct a clean, unpinned tab for a surface with no content id.
    pub fn new(pane_type: PaneType) -> Self {
        Self {
            pane_type,
            content_id: None,
            pinned: false,
            dirty: false,
            label_override: None,
        }
    }

    /// Whether the tab is of this kind and shows this content.
    pub fn shows(&self, kind: &PaneType, content: &str) -> bool {
        self.pane_type == *kind && self.content_id.as_deref() == Some(content)
    }

    /// The display label: the override if set, else the surface's default label. A note goes by its title; its id is
    /// never shown.
    pub fn label(&self) -> String {
        if self.pane_type == PaneType::LoomWikiPage {
            return self
                .label_override
                .clone()
                .filter(|title| !title.trim().is_empty() && self.content_id.as_ref() != Some(title))
                .unwrap_or_else(|| UNTITLED_NOTE.to_owned());
        }
        self.label_override
            .clone()
            .unwrap_or_else(|| self.pane_type.default_label().to_owned())
    }

    /// The de-duplication key: a tab is uniquely identified by its `(pane_type, content_id)` pair,
    /// matching React `uniqueOpenDocumentTabs()`. Two tabs with the same surface + content are the
    /// same logical tab and must not both exist in one bar.
    fn dedup_key(&self) -> (PaneType, Option<String>) {
        (self.pane_type.clone(), self.content_id.clone())
    }
}

/// The tab bar state for one pane region: an ordered list of tabs plus the active index.
///
/// Invariants maintained by every mutating method:
/// - `active_index < tabs.len()` whenever `tabs` is non-empty; `active_index == 0` when empty.
/// - pinned tabs always occupy the front of `tabs` (enforced by [`stabilize_pins`]).
/// - no two tabs share a `(pane_type, content_id)` key (enforced by [`new`] + [`insert_tab`]).
///
/// [`stabilize_pins`]: TabBarState::stabilize_pins
/// [`new`]: TabBarState::new
/// [`insert_tab`]: TabBarState::insert_tab
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabBarState {
    pub pane_id: PaneId,
    pub tabs: Vec<TabState>,
    pub active_index: usize,
}

impl TabBarState {
    /// Build a tab bar from an initial tab list, de-duplicated by `(pane_type, content_id)`
    /// (React `uniqueTabs()`), pin-stabilized so pinned tabs lead, and with `active_index` clamped
    /// into range (0 when empty).
    pub fn new(pane_id: PaneId, initial_tabs: Vec<TabState>) -> Self {
        let mut state = Self {
            pane_id,
            tabs: dedup_tabs(initial_tabs),
            active_index: 0,
        };
        state.stabilize_pins();
        state.clamp_active();
        state
    }

    /// The currently active tab, if any.
    pub fn active(&self) -> Option<&TabState> {
        self.tabs.get(self.active_index)
    }

    /// Activate the tab at `index` if it exists. Out-of-range indices are ignored (no panic).
    pub fn activate(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active_index = index;
        }
    }

    /// Move keyboard/active focus to the previous tab (wraps to the last). No-op when empty.
    pub fn activate_prev(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.active_index = (self.active_index + self.tabs.len() - 1) % self.tabs.len();
    }

    /// Move keyboard/active focus to the next tab (wraps to the first). No-op when empty.
    pub fn activate_next(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.active_index = (self.active_index + 1) % self.tabs.len();
    }

    /// Close the tab at `index`.
    ///
    /// - **Pinned tabs are protected**: closing a pinned tab is a no-op (returns `false`) so a tab
    ///   cannot be lost by accident. The contract requires this to never panic.
    /// - When the closed tab WAS the active one, the nearest remaining tab is activated: the tab that
    ///   slides into the freed slot (the former RIGHT neighbour) stays active at the SAME index, so
    ///   `close_tab(1)` on `[A, B, C]` active=1 yields `[A, C]` active=1 (C is now at index 1, per the
    ///   MT-007 acceptance criterion). When the closed active tab was the LAST tab there is no right
    ///   neighbour, so the new last tab (the left neighbour) becomes active.
    /// - When a tab BEFORE the active one is closed, `active_index` shifts left to keep pointing at
    ///   the same logical tab.
    ///
    /// Returns `true` if a tab was removed.
    pub fn close_tab(&mut self, index: usize) -> bool {
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        if tab.pinned {
            return false; // protected: pinned tabs cannot be closed
        }

        let was_active = index == self.active_index;
        self.tabs.remove(index);
        self.fix_active_after_remove(index, was_active);
        true
    }

    /// Recompute `active_index` after the tab at `removed_index` was removed. Shared by [`close_tab`]
    /// and [`take_tab`] so the "stay on the slid-in right neighbour, fall back to the new last tab"
    /// rule is defined once.
    ///
    /// [`close_tab`]: TabBarState::close_tab
    /// [`take_tab`]: TabBarState::take_tab
    fn fix_active_after_remove(&mut self, removed_index: usize, removed_was_active: bool) {
        if self.tabs.is_empty() {
            self.active_index = 0;
            return;
        }
        if removed_was_active {
            // The former right neighbour slid into `removed_index`; keep it active by staying at the
            // same index, clamped to the new last tab (covers closing the last tab -> left neighbour).
            self.active_index = removed_index.min(self.tabs.len() - 1);
        } else if removed_index < self.active_index {
            // A tab before the active one was removed; shift the active pointer left to follow it.
            self.active_index -= 1;
        }
    }

    /// Reorder the tab at `from` to position `to`, following the moved tab with `active_index`.
    /// Out-of-range `from`/`to` are ignored (no panic). `to` is clamped to the last valid slot.
    pub fn reorder_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || from == to {
            return;
        }
        let to = to.min(self.tabs.len() - 1);
        let moved_is_active = from == self.active_index;
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);

        if moved_is_active {
            self.active_index = to;
        } else {
            // The active tab did not move, but its index may shift because another tab was pulled
            // out from before/after it and reinserted elsewhere.
            self.active_index = reindex_after_move(self.active_index, from, to);
        }
    }

    /// Pin the tab at `index`, then re-stabilize so pinned tabs lead. The previously-active tab
    /// stays active (its index follows the reorder). Out-of-range indices are ignored.
    pub fn pin_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs[index].pinned = true;
        self.stabilize_pins();
    }

    /// Unpin the tab at `index`, then re-stabilize. Out-of-range indices are ignored.
    pub fn unpin_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs[index].pinned = false;
        self.stabilize_pins();
    }

    /// Toggle the dirty flag on the tab at `index`. Out-of-range indices are ignored.
    pub fn set_dirty(&mut self, index: usize, dirty: bool) {
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.dirty = dirty;
        }
    }

    /// Move all pinned tabs to the front, preserving the relative order WITHIN the pinned group and
    /// WITHIN the unpinned group (a stable partition). `active_index` is updated to keep pointing at
    /// the same logical tab after the partition.
    pub fn stabilize_pins(&mut self) {
        if self.tabs.is_empty() {
            self.active_index = 0;
            return;
        }
        // Identity-track the active tab so we can recover its new index after the stable partition.
        // We tag each tab with its original index, partition, then find where the active one landed.
        let active = self.active_index.min(self.tabs.len() - 1);
        let mut tagged: Vec<(usize, TabState)> = std::mem::take(&mut self.tabs)
            .into_iter()
            .enumerate()
            .collect();
        // Stable partition: pinned first. `sort_by_key` is stable in std, so relative order within
        // each group is preserved.
        tagged.sort_by_key(|(_, t)| !t.pinned); // false(pinned)=0 sorts before true(unpinned)=1
        let new_active = tagged
            .iter()
            .position(|(orig, _)| *orig == active)
            .unwrap_or(0);
        self.tabs = tagged.into_iter().map(|(_, t)| t).collect();
        self.active_index = new_active;
    }

    /// Insert a tab, de-duplicated by `(pane_type, content_id)`: if a tab with the same key already
    /// exists it is activated instead of duplicated (React `uniqueOpenDocumentTabs` semantics).
    /// Returns the index the tab occupies (existing or newly appended), after pin stabilization.
    pub fn insert_tab(&mut self, tab: TabState) -> usize {
        let key = tab.dedup_key();
        if let Some(existing) = self.tabs.iter().position(|t| t.dedup_key() == key) {
            self.active_index = existing;
            return existing;
        }
        self.tabs.push(tab);
        let appended = self.tabs.len() - 1;
        self.active_index = appended;
        self.stabilize_pins();
        // After stabilization the appended tab may have a new index; find it by key.
        self.tabs
            .iter()
            .position(|t| t.dedup_key() == key)
            .unwrap_or(appended)
    }

    /// Give every tab the page that shows its content. Tabs that become the same one are one tab.
    pub fn retype_tabs(&mut self, page_of: fn(PaneType, Option<&str>) -> PaneType) {
        let active = self.active_index;
        let mut kept: Vec<TabState> = Vec::with_capacity(self.tabs.len());
        for (index, mut tab) in std::mem::take(&mut self.tabs).into_iter().enumerate() {
            tab.pane_type = page_of(tab.pane_type, tab.content_id.as_deref());
            let position = kept.iter().position(|other| other.dedup_key() == tab.dedup_key());
            if index == active {
                self.active_index = position.unwrap_or(kept.len());
            }
            if position.is_none() {
                kept.push(tab);
            }
        }
        self.tabs = kept;
    }

    /// Insert a tab at a SPECIFIC position (used by inter-pane drop). De-duplicates by key; if the
    /// tab already exists it is activated in place. `insert_before` clamps to the end
    /// ([`usize::MAX`] appends). Pin stabilization runs after insertion so pinned tabs stay leading.
    pub fn insert_tab_at(&mut self, tab: TabState, insert_before: usize) -> usize {
        let key = tab.dedup_key();
        if let Some(existing) = self.tabs.iter().position(|t| t.dedup_key() == key) {
            self.active_index = existing;
            return existing;
        }
        let pos = insert_before.min(self.tabs.len());
        self.tabs.insert(pos, tab);
        self.active_index = pos;
        self.stabilize_pins();
        self.tabs
            .iter()
            .position(|t| t.dedup_key() == key)
            .unwrap_or(pos)
    }

    /// Remove and return the tab at `index` WITHOUT the pinned-tab protection (used by inter-pane
    /// drag, which moves a tab rather than closing it). Adjusts `active_index` like [`close_tab`].
    /// Returns `None` for an out-of-range index.
    ///
    /// [`close_tab`]: TabBarState::close_tab
    pub fn take_tab(&mut self, index: usize) -> Option<TabState> {
        if index >= self.tabs.len() {
            return None;
        }
        let was_active = index == self.active_index;
        let tab = self.tabs.remove(index);
        self.fix_active_after_remove(index, was_active);
        Some(tab)
    }

    fn clamp_active(&mut self) {
        if self.tabs.is_empty() {
            self.active_index = 0;
        } else if self.active_index >= self.tabs.len() {
            self.active_index = self.tabs.len() - 1;
        }
    }
}

/// De-duplicate a tab list by `(pane_type, content_id)`, preserving first-seen order
/// (React `uniqueTabs()` / `uniqueOpenDocumentTabs()`).
fn dedup_tabs(tabs: Vec<TabState>) -> Vec<TabState> {
    let mut seen: Vec<(PaneType, Option<String>)> = Vec::new();
    let mut out = Vec::with_capacity(tabs.len());
    for tab in tabs {
        let key = tab.dedup_key();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(tab);
    }
    out
}

/// Recompute an index that did NOT itself move, after the tab at `from` was removed and reinserted
/// at `to`. Used to keep `active_index` pointing at the same logical tab through a reorder.
fn reindex_after_move(idx: usize, from: usize, to: usize) -> usize {
    if from < to {
        // Tab pulled from the left and reinserted to the right: everything in (from, to] shifts left.
        if idx > from && idx <= to {
            idx - 1
        } else {
            idx
        }
    } else {
        // Tab pulled from the right and reinserted to the left: everything in [to, from) shifts right.
        if idx >= to && idx < from {
            idx + 1
        } else {
            idx
        }
    }
}

/// Drag payload carried while a tab is being dragged. Carries the SOURCE pane + tab index plus a snapshot of the tab so the
/// drop handler can reconstruct the moved [`TabState`] without re-locking the source bar.
#[derive(Debug, Clone, PartialEq)]
pub struct TabDragPayload {
    pub source_pane_id: PaneId,
    pub tab_index: usize,
    pub pane_type: PaneType,
    pub content_id: Option<String>,
    pub pinned: bool,
    pub dirty: bool,
    pub label_override: Option<String>,
}

impl TabDragPayload {
    /// Snapshot a tab into a drag payload.
    pub fn from_tab(source_pane_id: PaneId, tab_index: usize, tab: &TabState) -> Self {
        Self {
            source_pane_id,
            tab_index,
            pane_type: tab.pane_type.clone(),
            content_id: tab.content_id.clone(),
            pinned: tab.pinned,
            dirty: tab.dirty,
            label_override: tab.label_override.clone(),
        }
    }

    /// Reconstruct the [`TabState`] the payload represents.
    pub fn to_tab(&self) -> TabState {
        TabState {
            pane_type: self.pane_type.clone(),
            content_id: self.content_id.clone(),
            pinned: self.pinned,
            dirty: self.dirty,
            label_override: self.label_override.clone(),
        }
    }
}

/// Where a dragged tab should be dropped: into `target_pane_id` at position `insert_before_index`
/// ([`usize::MAX`] = append).
#[derive(Debug, Clone, PartialEq)]
pub struct TabDropTarget {
    pub target_pane_id: PaneId,
    pub insert_before_index: usize,
}

/// Apply a completed inter-pane drag/drop to a pair of tab bars: remove the dragged tab from the
/// SOURCE bar and insert it into the TARGET bar at `insert_before_index`. This is the single mutation
/// point for a cross-pane move so the source-remove and target-insert happen atomically together —
/// preventing the red-team "duplicated or lost tab" failure where two independent handlers mutate in
/// the same frame.
///
/// Same-pane drop (`source == target`) is treated as a reorder within that bar.
///
/// Returns `true` if the move was applied.
pub fn apply_drop(
    payload: &TabDragPayload,
    target: &TabDropTarget,
    source_bar: &mut TabBarState,
    target_bar: &mut TabBarState,
) -> bool {
    debug_assert_eq!(
        source_bar.pane_id, payload.source_pane_id,
        "source bar must match payload"
    );
    debug_assert_eq!(
        target_bar.pane_id, target.target_pane_id,
        "target bar must match target"
    );

    if payload.source_pane_id == target.target_pane_id {
        // Same pane: a reorder, not a cross-pane move. (Callers normally pass the SAME bar twice via
        // `apply_drop_same_pane`; this guard keeps `apply_drop` correct if they don't.)
        source_bar.reorder_tab(payload.tab_index, target.insert_before_index);
        return true;
    }

    let Some(tab) = source_bar.take_tab(payload.tab_index) else {
        return false; // stale index (source changed mid-drag); drop is a no-op rather than a panic
    };
    target_bar.insert_tab_at(tab, target.insert_before_index);
    true
}

/// Apply a same-pane reorder drop (source and target are the one bar). Separate entry point because
/// [`apply_drop`] needs two distinct `&mut` borrows, which Rust forbids for the same bar.
pub fn apply_drop_same_pane(
    payload: &TabDragPayload,
    target: &TabDropTarget,
    bar: &mut TabBarState,
) {
    bar.reorder_tab(payload.tab_index, target.insert_before_index);
}
