//! Visual rows of paired diff hunks and synchronized pane offsets.

use std::ops::Range;

/// One visual row of the synchronized-scroll line map: the (left_line, right_line) pair the row
/// corresponds to. `None` on a side means the row exists only on the other side (an added/removed
/// line). Built from the diff blocks so a visual row maps to the correct buffer line on each pane.
pub type SyncRow = (Option<usize>, Option<usize>);

/// Which side last drove a synchronized scroll, so the panel applies the mapped offset to the OTHER
/// side without feedback-looping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// Synchronized-scroll state for the side-by-side view (MT step 2). Holds the last-known scroll
/// offsets and which side changed last, plus the visual-row line map both ends look up through.
#[derive(Clone, Debug, Default)]
pub struct SyncScrollState {
    /// The line map: one entry per visual row, `(left_line, right_line)`.
    pub line_map: Vec<SyncRow>,
    /// Last applied left scroll offset (px).
    pub left_scroll_offset: f32,
    /// Last applied right scroll offset (px).
    pub right_scroll_offset: f32,
    /// Which side last changed (drives the one-shot scroll request to the other side).
    pub last_changed: Option<Side>,
}

/// Each hunk is the pair of half-open line ranges supplied by the diff engine.
/// An insertion or deletion has an empty side. Uneven replacements pad the shorter side.
pub fn build_line_map(
    hunks: impl IntoIterator<Item = (Range<usize>, Range<usize>)>,
) -> Vec<SyncRow> {
    let mut map = Vec::new();
    for (mut left, mut right) in hunks {
        let rows = left.len().max(right.len());
        map.extend((0..rows).map(|_| (left.next(), right.next())));
    }
    map
}

/// A removed line maps to the first right line at or after its row.
/// Only when the right pane has no later line do we search backward.
pub fn right_line_for_left_line(line_map: &[SyncRow], left_line: usize) -> Option<usize> {
    // Find the visual row whose left side is `left_line`.
    let row = line_map.iter().position(|(l, _)| *l == Some(left_line))?;
    // Walk forward from that row to the first row that has a right line; if none, walk backward.
    for (_, r) in line_map.iter().skip(row) {
        if let Some(r) = r {
            return Some(*r);
        }
    }
    for (_, r) in line_map.iter().take(row).rev() {
        if let Some(r) = r {
            return Some(*r);
        }
    }
    None
}

/// An added line uses the same forward-then-backward rule in the left pane.
pub fn left_line_for_right_line(line_map: &[SyncRow], right_line: usize) -> Option<usize> {
    let row = line_map.iter().position(|(_, r)| *r == Some(right_line))?;
    for (l, _) in line_map.iter().skip(row) {
        if let Some(l) = l {
            return Some(*l);
        }
    }
    for (l, _) in line_map.iter().take(row).rev() {
        if let Some(l) = l {
            return Some(*l);
        }
    }
    None
}

impl SyncScrollState {
    /// Record the offsets observed after rendering and return the pane to scroll.
    /// When both panes move together, the last driver keeps precedence.
    pub fn update(&mut self, line_height: f32, left: f32, right: f32) -> Option<(Side, f32)> {
        if line_height <= 0.0 {
            return None;
        }
        let left_changed = (left - self.left_scroll_offset).abs() >= line_height * 0.5;
        let right_changed = (right - self.right_scroll_offset).abs() >= line_height * 0.5;
        self.left_scroll_offset = left;
        self.right_scroll_offset = right;
        let driver = match (left_changed, right_changed) {
            (true, false) => Side::Left,
            (false, true) => Side::Right,
            (true, true) => self.last_changed?,
            (false, false) => return None,
        };
        self.last_changed = Some(driver);
        let source = match driver {
            Side::Left => left,
            Side::Right => right,
        };
        let line = (source / line_height).floor().max(0.0) as usize;
        let fractional = source - line as f32 * line_height;
        let (pane, mapped, offset) = match driver {
            Side::Left => (
                Side::Right,
                right_line_for_left_line(&self.line_map, line),
                &mut self.right_scroll_offset,
            ),
            Side::Right => (
                Side::Left,
                left_line_for_right_line(&self.line_map, line),
                &mut self.left_scroll_offset,
            ),
        };
        *offset = mapped.unwrap_or(line) as f32 * line_height + fractional;
        Some((pane, *offset))
    }
}
