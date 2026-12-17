//! The pending anchor of an Alt+Shift box-selection drag and the bounds it selects.
//!
//! The host keeps pointer routing, hit testing, byte/column conversion, its locks and the cursor set
//! (`handshake_text_mechanics`). It hands this crate logical positions and modifier state only.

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

#[cfg(test)]
mod tests {
    use super::*;

    const BOX: DragModifiers = DragModifiers {
        alt: true,
        shift: true,
    };
    const ALT: DragModifiers = DragModifiers {
        alt: true,
        shift: false,
    };
    const SHIFT: DragModifiers = DragModifiers {
        alt: false,
        shift: true,
    };
    const PLAIN: DragModifiers = DragModifiers {
        alt: false,
        shift: false,
    };

    fn at(line: usize, column: usize) -> LineColumn {
        LineColumn { line, column }
    }

    #[test]
    fn box_press_replaces_the_anchor_and_release_consumes_it_once() {
        let mut drag = BoxSelectionDrag::new();
        drag.press(BOX, Some(at(1, 2)));
        drag.press(BOX, Some(at(4, 7)));

        assert_eq!(drag.release(BOX), Some(at(4, 7)));
        assert_eq!(drag.release(BOX), None);
    }

    #[test]
    fn failed_hit_and_alt_only_press_keep_the_anchor() {
        let mut drag = BoxSelectionDrag::new();
        drag.press(BOX, Some(at(1, 2)));
        drag.press(BOX, None);
        drag.press(ALT, Some(at(9, 9)));
        drag.press(ALT, None);

        assert_eq!(drag.release(BOX), Some(at(1, 2)));
    }

    #[test]
    fn plain_or_shift_press_clears_the_anchor_even_without_a_hit() {
        for modifiers in [PLAIN, SHIFT] {
            for hit in [None, Some(at(3, 3))] {
                let mut drag = BoxSelectionDrag::new();
                drag.press(BOX, Some(at(1, 2)));
                drag.press(modifiers, hit);
                assert_eq!(drag.release(BOX), None, "{modifiers:?} {hit:?}");
            }
        }
    }

    #[test]
    fn release_without_both_modifiers_consumes_without_yielding() {
        for modifiers in [PLAIN, ALT, SHIFT] {
            let mut drag = BoxSelectionDrag::new();
            drag.press(BOX, Some(at(1, 2)));
            assert_eq!(drag.release(modifiers), None, "{modifiers:?}");
            assert_eq!(drag.release(BOX), None, "{modifiers:?} left the anchor");
        }
    }

    #[test]
    fn every_drag_direction_gives_the_same_bounds() {
        let expected = BoxBounds {
            first_line: 2,
            last_line: 4,
            start_column: 3,
            end_column: 7,
        };
        for (a, b) in [
            (at(2, 3), at(4, 7)),
            (at(4, 7), at(2, 3)),
            (at(2, 7), at(4, 3)),
            (at(4, 3), at(2, 7)),
        ] {
            assert_eq!(BoxBounds::between(a, b), expected);
        }
        assert_eq!(expected.lines().collect::<Vec<_>>(), [2, 3, 4]);

        let caret_column = BoxBounds::between(at(5, 6), at(5, 6));
        assert_eq!(caret_column.start_column, caret_column.end_column);
        assert_eq!(caret_column.lines().count(), 1);
    }
}
