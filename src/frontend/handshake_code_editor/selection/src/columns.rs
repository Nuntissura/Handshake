//! Selecting a block of columns, with the mouse or the keyboard.

use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::{Cursor, CursorSet};

use crate::lines::{byte_at_column, line_of, line_start, line_text, seen_column};
use crate::{BoxBounds, LineColumn, Selections};

/// One step of a block that grows by keyboard. Up and down take the number of lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnStep {
    Left,
    Right,
    Up(usize),
    Down(usize),
}

/// The two corners of a block and the cursors they gave.
#[derive(Debug, Clone)]
pub(crate) struct Block {
    anchor: LineColumn,
    active: LineColumn,
    cursors: CursorSet,
}

pub(crate) fn place(at: usize, tab: usize, buffer: &TextBuffer) -> LineColumn {
    let line = line_of(at, buffer);
    let column = seen_column(&line_text(line, buffer), at - line_start(line, buffer), tab);
    LineColumn { line, column }
}

impl Selections {
    /// One selection per line of `bounds`, whose columns count characters.
    pub fn select_box(&mut self, bounds: BoxBounds, buffer: &TextBuffer) {
        let corner = |line, column| LineColumn { line, column };
        let anchor = corner(bounds.first_line, bounds.start_column);
        let active = corner(bounds.last_line, bounds.end_column);
        self.select_block(anchor, active, 1, buffer);
    }

    /// The block between two corners whose columns are as seen, with tabs `tab` wide. Lines that end before the
    /// block get no cursor, unless all of them do.
    pub fn select_block(
        &mut self,
        anchor: LineColumn,
        active: LineColumn,
        tab: usize,
        buffer: &TextBuffer,
    ) {
        let last = buffer.len_lines().saturating_sub(1);
        let (first_line, last_line) = (
            anchor.line.min(active.line),
            anchor.line.max(active.line).min(last),
        );
        let left = anchor.column.min(active.column);
        let mut inside = Vec::new();
        let mut ends = Vec::new();
        for line in first_line..=last_line {
            let text = line_text(line, buffer);
            let start = line_start(line, buffer);
            let from = start + byte_at_column(&text, anchor.column, tab);
            let to = start + byte_at_column(&text, active.column, tab);
            if seen_column(&text, text.len(), tab) >= left {
                inside.push(Cursor::selection(from, to));
            } else {
                ends.push(Cursor::caret(start + text.len()));
            }
        }
        self.cursors
            .set_cursors(if inside.is_empty() { ends } else { inside }, buffer);
        self.block = Some(Block {
            anchor,
            active,
            cursors: self.cursors.clone(),
        });
    }

    /// Ctrl+Shift+Alt+arrow. Goes on with the last block while its cursors stand, else from the primary one.
    pub fn grow_block(&mut self, step: ColumnStep, tab: usize, buffer: &TextBuffer) {
        let running = self
            .block
            .take()
            .filter(|block| block.cursors == self.cursors);
        let (anchor, mut active) = match running {
            Some(block) => (block.anchor, block.active),
            None => {
                let primary = self.cursors.primary();
                (
                    place(primary.anchor, tab, buffer),
                    place(primary.head, tab, buffer),
                )
            }
        };
        let last = buffer.len_lines().saturating_sub(1);
        match step {
            ColumnStep::Left => active.column = active.column.saturating_sub(1),
            ColumnStep::Right => {
                let lines = anchor.line.min(active.line)..=anchor.line.max(active.line).min(last);
                let widest = lines.map(|line| {
                    let text = line_text(line, buffer);
                    seen_column(&text, text.len(), tab)
                });
                active.column =
                    (active.column + 1).min(widest.max().unwrap_or(0).max(active.column));
            }
            ColumnStep::Up(lines) => active.line = active.line.saturating_sub(lines),
            ColumnStep::Down(lines) => active.line = (active.line + lines).min(last),
        }
        self.select_block(anchor, active, tab, buffer);
    }
}
