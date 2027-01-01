//! The pending anchor of an Alt+Shift box-selection drag and the bounds it selects.

use std::ops::RangeInclusive;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineColumn {
    pub line: usize,
    pub column: usize,
}

/// A primary press or release, reduced to what the drag rule reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragModifiers {
    pub alt: bool,
    pub shift: bool,
}

impl DragModifiers {
    pub fn selects_box(self) -> bool {
        self.alt && self.shift
    }
}

#[derive(Debug, Default)]
pub struct BoxSelectionDrag {
    anchor: Option<LineColumn>,
}

impl BoxSelectionDrag {
    pub fn new() -> Self {
        Self::default()
    }

    /// A primary press inside the painted row region; the host does not report presses outside it.
    ///
    /// Alt+Shift with a valid hit replaces the anchor and without one changes nothing. Alt alone adds
    /// a cursor, so a pending anchor stays. Any other press abandons the drag, hit or not.
    pub fn press(&mut self, modifiers: DragModifiers, hit: Option<LineColumn>) {
        if modifiers.selects_box() {
            if hit.is_some() {
                self.anchor = hit;
            }
        } else if !modifiers.alt {
            self.anchor = None;
        }
    }

    /// A primary release anywhere. It always consumes the anchor, so a release that cannot be mapped
    /// to text cannot leave a drag behind. The anchor is returned only while both modifiers are held.
    pub fn release(&mut self, modifiers: DragModifiers) -> Option<LineColumn> {
        self.anchor.take().filter(|_| modifiers.selects_box())
    }
}

/// Lines are inclusive, columns half-open. Equal columns are a valid zero-width box: one caret per line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxBounds {
    pub first_line: usize,
    pub last_line: usize,
    pub start_column: usize,
    pub end_column: usize,
}

impl BoxBounds {
    /// Normalizes two opposite corners given in any order.
    pub fn between(a: LineColumn, b: LineColumn) -> Self {
        Self {
            first_line: a.line.min(b.line),
            last_line: a.line.max(b.line),
            start_column: a.column.min(b.column),
            end_column: a.column.max(b.column),
        }
    }

    pub fn lines(self) -> RangeInclusive<usize> {
        self.first_line..=self.last_line
    }
}
