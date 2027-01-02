//! Selecting with the mouse: a press places the caret or takes a word or a line, Shift extends, and a drag
//! grows the selection by the same unit. The host turns a position on screen into a byte offset.

use std::ops::Range;

use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::Cursor;

use crate::columns::place;
use crate::lines::{line_of, line_start, run_around};
use crate::{LineColumn, Selections};

/// Presses that follow each other fast enough on one spot count up: one, two (word), three (line), four (all).
#[derive(Debug, Default)]
pub struct ClickStreak {
    last: Option<(f64, f32, f32)>,
    count: u8,
}

impl ClickStreak {
    const SECONDS: f64 = 0.4;
    const PIXELS: f32 = 6.0;

    pub fn press(&mut self, time: f64, x: f32, y: f32) -> u8 {
        let again = self.last.is_some_and(|(then, at_x, at_y)| {
            time - then <= Self::SECONDS
                && (x - at_x).abs() <= Self::PIXELS
                && (y - at_y).abs() <= Self::PIXELS
        });
        self.count = if again { self.count % 4 + 1 } else { 1 };
        self.last = Some((time, x, y));
        self.count
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Character,
    Word,
    Line,
    /// A block of columns, with tabs this wide.
    Column(usize),
}

/// A selection being dragged: what the press took, and the unit it grows by.
#[derive(Debug, Clone)]
pub(crate) struct PointerDrag {
    unit: Unit,
    origin: Range<usize>,
}

fn unit_at(unit: Unit, at: usize, buffer: &TextBuffer) -> Range<usize> {
    match unit {
        Unit::Character | Unit::Column(_) => at..at,
        Unit::Word => run_around(at, buffer),
        Unit::Line => {
            let line = line_of(at, buffer);
            line_start(line, buffer)..line_start(line + 1, buffer)
        }
    }
}

impl Selections {
    /// A press at byte `at`. `clicks` comes from [`ClickStreak`]; `extend` is Shift.
    pub fn pointer_press(&mut self, at: usize, clicks: u8, extend: bool, buffer: &TextBuffer) {
        let at = at.min(buffer.len_bytes());
        if clicks == 4 && !extend {
            self.drag = None;
            self.select_all(buffer);
            return;
        }
        let unit = match clicks {
            2 if !extend => Unit::Word,
            3 if !extend => Unit::Line,
            _ => self.column_mode.map_or(Unit::Character, Unit::Column),
        };
        let origin = if extend {
            let anchor = self.cursors.primary().anchor.min(buffer.len_bytes());
            anchor..anchor
        } else {
            unit_at(unit, at, buffer)
        };
        let head = if extend { at } else { origin.end };
        if let Unit::Column(tab) = unit {
            let corner = |at| place(at, tab, buffer);
            self.select_block(corner(origin.start), corner(head), tab, buffer);
        } else {
            self.select_only(origin.start, head, buffer);
        }
        self.drag = Some(PointerDrag { unit, origin });
    }

    /// The pointer moved to byte `at` with the button still down. Returns whether a drag is under way.
    pub fn pointer_drag(&mut self, at: usize, buffer: &TextBuffer) -> bool {
        let Some(PointerDrag { unit, origin }) = self.drag.clone() else {
            return false;
        };
        if let Unit::Column(tab) = unit {
            return self.column_drag(place(at.min(buffer.len_bytes()), tab, buffer), buffer);
        }
        let here = unit_at(unit, at.min(buffer.len_bytes()), buffer);
        if here.start < origin.start {
            self.select_only(origin.end, here.start, buffer);
        } else {
            self.select_only(origin.start, here.end.max(origin.end), buffer);
        }
        true
    }

    /// Like [`Self::pointer_drag`] in column selection mode, for a pointer that can be behind the end of its line.
    /// The column is as seen. Returns whether a block is being dragged.
    pub fn column_drag(&mut self, to: LineColumn, buffer: &TextBuffer) -> bool {
        let Some(PointerDrag { unit, origin }) = self.drag.clone() else {
            return false;
        };
        let Unit::Column(tab) = unit else {
            return false;
        };
        self.select_block(place(origin.start, tab, buffer), to, tab, buffer);
        true
    }

    pub fn pointer_release(&mut self) {
        self.drag = None;
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Whether byte `at` is inside selected text, so that a press there can start moving that text.
    pub fn is_selected(&self, at: usize) -> bool {
        self.cursors
            .cursors()
            .iter()
            .any(|cursor| cursor.is_selection() && cursor.range().contains(&at))
    }

    fn select_only(&mut self, anchor: usize, head: usize, buffer: &TextBuffer) {
        self.cursors
            .set_cursors(vec![Cursor::selection(anchor, head)], buffer);
    }
}
