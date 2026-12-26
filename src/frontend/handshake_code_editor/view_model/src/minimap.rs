//! Geometry of the minimap shared by painting and pointer requests.

use std::ops::Range;

/// The tallest a minimap row is drawn.
const MAX_ROW_HEIGHT: f32 = 3.0;
/// A line this long or longer fills the width of the minimap.
const FULL_WIDTH_COLUMNS: usize = 80;

/// Lines represented by each painted row. Empty documents and subpixel panels use one.
pub fn compression_ratio(total_lines: usize, panel_height: f32) -> usize {
    let rows = panel_height.floor().max(0.0) as usize;
    if rows == 0 {
        1
    } else {
        total_lines.div_ceil(rows).max(1)
    }
}

pub fn row_for_line(line: usize, ratio: usize) -> usize {
    line / ratio.max(1)
}

pub fn line_for_row(row: usize, ratio: usize) -> usize {
    row.saturating_mul(ratio.max(1))
}

/// A resize may precede the next refresh of the row cache. Use the actual cached
/// count for drawing and hit testing, but the live document for line clamping.
pub struct MinimapLayout {
    total_lines: usize,
    panel_height: f32,
    ratio: usize,
    pub row_height: f32,
}

impl MinimapLayout {
    pub fn new(total_lines: usize, panel_height: f32, cached_rows: usize) -> Self {
        Self {
            total_lines,
            panel_height,
            ratio: compression_ratio(total_lines, panel_height),
            row_height: (panel_height / cached_rows.max(1) as f32).clamp(1.0, MAX_ROW_HEIGHT),
        }
    }

    pub fn visible_rows(&self, visible: Range<usize>) -> Option<Range<usize>> {
        let start = visible.start.min(self.total_lines);
        let end = visible.end.min(self.total_lines);
        (end > start)
            .then(|| row_for_line(start, self.ratio)..row_for_line(end - 1, self.ratio) + 1)
    }

    pub fn line_at(&self, y: f32) -> usize {
        let row = (y.clamp(0.0, self.panel_height) / self.row_height).floor() as usize;
        line_for_row(row, self.ratio).min(self.total_lines.saturating_sub(1))
    }

    pub fn columns(lengths: &[usize], row: usize) -> usize {
        lengths
            .get(row)
            .copied()
            .unwrap_or(0)
            .min(FULL_WIDTH_COLUMNS)
    }

    pub fn row_width(width: f32, columns: usize) -> f32 {
        width * columns as f32 / FULL_WIDTH_COLUMNS as f32
    }
}
