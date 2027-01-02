//! The rows of code as the last frame really drew them, with and without word wrap. Every step from a place on the
//! screen to the text, and from the text to the screen, is made here.

use std::ops::Range;
use std::sync::Arc;

use super::buffer::TextBuffer;
use super::cursor::line_col_to_byte;
use super::word_wrap::VisualRow;

/// The text of a row where it was drawn. A tab or a wide letter takes the room that it has on the screen.
pub(super) struct DrawnText {
    pub left: f32,
    pub galley: Arc<egui::Galley>,
}

pub(super) struct PaintedRow {
    pub row: VisualRow,
    /// `None` for a right-to-left row, which is drawn in another order than its text.
    pub drawn: Option<DrawnText>,
}

#[derive(Default)]
pub(super) struct PaintedRows {
    pub left: f32,
    pub top: f32,
    pub line_height: f32,
    pub glyph_width: f32,
    pub rows: Vec<PaintedRow>,
}

impl PaintedRows {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn height(&self) -> f32 {
        self.rows.len() as f32 * self.line_height
    }

    /// The top of the row at `index`.
    pub fn y(&self, index: usize) -> f32 {
        self.top + index as f32 * self.line_height
    }

    /// The left edge of the character at `column` of the row at `index`.
    pub fn x(&self, index: usize, column: usize) -> f32 {
        match &self.rows[index].drawn {
            Some(text) => text.left + text.galley.pos_from_cursor(egui::text::CCursor::new(column)).min.x,
            None => self.left + column as f32 * self.glyph_width,
        }
    }

    /// The place in the text that is nearest to `pos`, and whether that is the end of a row that goes on in the next one.
    /// Above, below and beside the rows it is the nearest row.
    pub fn byte_at(&self, pos: egui::Pos2, buffer: &TextBuffer) -> Option<(usize, bool)> {
        if self.line_height <= 0.0 || self.glyph_width <= 0.0 {
            return None;
        }
        let index = ((pos.y - self.top).max(0.0) / self.line_height) as usize;
        let painted = self.rows.get(index).or(self.rows.last())?;
        let column = match &painted.drawn {
            Some(text) => {
                let inside = egui::vec2(pos.x - text.left, text.galley.size().y / 2.0);
                text.galley.cursor_from_pos(inside).index
            }
            None => ((pos.x - self.left).max(0.0) / self.glyph_width).round() as usize,
        };
        let row = &painted.row;
        let first = buffer.byte_to_char(row.byte_start)?;
        let last = buffer.byte_to_char(content_end(row, buffer))?;
        let byte = buffer.char_to_byte((first + column).min(last))?;
        let goes_on = row.byte_end < line_col_to_byte(row.logical_line, usize::MAX, buffer);
        Some((byte, goes_on && byte == row.byte_end))
    }

    /// The row and the top left corner of the character at `byte`, or `None` when it is not on the screen.
    pub fn place(&self, byte: usize, buffer: &TextBuffer) -> Option<(usize, egui::Pos2)> {
        let index = self.rows.partition_point(|painted| painted.row.byte_start <= byte).checked_sub(1)?;
        let row = &self.rows[index].row;
        // The end of the document belongs to its last line; every other end belongs to the next row.
        let ends_document = byte == row.byte_end
            && byte == buffer.len_bytes()
            && buffer.byte_to_line(byte) == Some(row.logical_line);
        if byte >= row.byte_end && !ends_document {
            return None;
        }
        Some((index, egui::pos2(self.x(index, column(row, byte, buffer)), self.y(index))))
    }

    /// The top left corner of a caret at `byte`. With `ends_row` it stands at the end of its row, and not at the start of
    /// the next row.
    pub fn caret(&self, byte: usize, ends_row: bool, buffer: &TextBuffer) -> Option<egui::Pos2> {
        if !ends_row {
            return self.place(byte, buffer).map(|(_, place)| place);
        }
        let index = self.rows.iter().position(|painted| painted.row.byte_end == byte)?;
        let column = column(&self.rows[index].row, byte, buffer);
        Some(egui::pos2(self.x(index, column), self.y(index)))
    }

    /// One rectangle for each row that shows a part of `range`. A selected line end is as wide as a character.
    pub fn rects(&self, range: &Range<usize>, buffer: &TextBuffer) -> Vec<egui::Rect> {
        let first = self.rows.partition_point(|painted| painted.row.byte_end <= range.start);
        let mut rects = Vec::new();
        for (index, painted) in self.rows.iter().enumerate().skip(first) {
            let row = &painted.row;
            if row.byte_start >= range.end {
                break;
            }
            let content_end = content_end(row, buffer);
            let from = self.x(index, column(row, range.start.clamp(row.byte_start, content_end), buffer));
            let mut to = self.x(index, column(row, range.end.min(content_end), buffer));
            if range.end > content_end && content_end < row.byte_end {
                to = to.max(from + self.glyph_width);
            }
            if to > from {
                let y = self.y(index);
                rects.push(egui::Rect::from_min_max(
                    egui::pos2(from, y),
                    egui::pos2(to, y + self.line_height),
                ));
            }
        }
        rects
    }

    /// The parts of the text that the rows show, without the folded lines between them.
    pub fn parts(&self) -> Vec<Range<usize>> {
        let mut parts: Vec<Range<usize>> = Vec::new();
        for PaintedRow { row, .. } in &self.rows {
            match parts.last_mut() {
                Some(last) if last.end == row.byte_start => last.end = row.byte_end,
                _ => parts.push(row.byte_range()),
            }
        }
        parts
    }

    /// The lines that begin on the screen, with the row of each.
    pub fn first_rows(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, painted)| painted.row.is_first_fragment())
            .map(|(index, painted)| (index, painted.row.logical_line))
    }
}

/// The end of the row's text, without the line break.
fn content_end(row: &VisualRow, buffer: &TextBuffer) -> usize {
    line_col_to_byte(row.logical_line, usize::MAX, buffer)
        .min(row.byte_end)
        .max(row.byte_start)
}

fn column(row: &VisualRow, byte: usize, buffer: &TextBuffer) -> usize {
    let at = |byte| buffer.byte_to_char(byte).unwrap_or(0);
    at(byte).saturating_sub(at(row.byte_start))
}
