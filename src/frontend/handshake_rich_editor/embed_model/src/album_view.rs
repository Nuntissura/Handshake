//! Album embed renderer (WP-KERNEL-012 MT-014).
//!
//! An `album` embed renders its members as a WRAPPING grid of thumbnails (3 per row by
//! default — AC-6). Clicking a thumbnail opens a full-size modal (`egui::Window`) showing that
//! member. The modal's open member is held in [`AlbumViewState`], stored per embed node in
//! `RichEditorState` so the modal survives across frames until dismissed.
//!
//! AccessKit author_ids (the AC-6 contract ids):
//!   - grid container: `album-{ref_value}`
//!   - each cell: `album-cell-{asset_id}`

/// Default number of thumbnails per row in the album grid (AC-6).
pub const ALBUM_COLUMNS: usize = 3;

/// Per-embed album view state: which member (by index) is currently open in the full-size
/// modal, or `None` when the modal is closed. Stored per embed node (keyed by ref_value).
#[derive(Debug, Clone, Default)]
pub struct AlbumViewState {
    /// The index of the member shown full-size in the modal, or `None` if the modal is closed.
    pub open_index: Option<usize>,
}

impl AlbumViewState {
    /// A fresh state with the modal closed.
    pub fn new() -> Self {
        Self { open_index: None }
    }

    /// Open the modal on member `index` (clamped to `0..len`; a no-op when `len == 0`).
    pub fn open(&mut self, index: usize, len: usize) {
        if len == 0 {
            self.open_index = None;
        } else {
            self.open_index = Some(index.min(len - 1));
        }
    }

    /// Close the modal.
    pub fn close(&mut self) {
        self.open_index = None;
    }

    /// True when the modal is open.
    pub fn is_open(&self) -> bool {
        self.open_index.is_some()
    }
}

/// The AccessKit author_id for the album grid container (AC-6: `album-{ref_value}`). The
/// `ref_value` is the raw comma-list (matching the React `album-{ref_value}` id), so the
/// container is addressable by its exact document ref.
pub fn grid_author_id(ref_value: &str) -> String {
    format!("album-{ref_value}")
}

/// The AccessKit author_id for one album cell (AC-6: `album-cell-{asset_id}`).
pub fn cell_author_id(asset_id: &str) -> String {
    format!("album-cell-{asset_id}")
}

/// The number of rows a `count`-member album occupies at `columns` per row (ceil division).
/// Used to reserve grid height; pure arithmetic, unit-tested with no GPU.
pub fn row_count(count: usize, columns: usize) -> usize {
    let cols = columns.max(1);
    count.div_ceil(cols)
}

/// The `(row, col)` grid position of the `index`-th member at `columns` per row.
pub fn grid_position(index: usize, columns: usize) -> (usize, usize) {
    let cols = columns.max(1);
    (index / cols, index % cols)
}
