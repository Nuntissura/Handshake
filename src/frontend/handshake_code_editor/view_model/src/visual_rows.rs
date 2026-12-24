//! Which rows a wrapped, folded document has, without laying out all of it on every frame.

use std::ops::Range;

use handshake_code_structure::folding::FoldSet;
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::word_wrap::{
    count_visual_rows_for_line, layout_visual_rows, VisualRow, WrapConfig,
};

/// Everything the row count depends on. The host supplies its buffer and fold revisions.
#[derive(Clone, Copy, Debug)]
pub struct RowInputs {
    pub buffer_revision: u64,
    pub fold_revision: u64,
    /// Lines left after folding.
    pub visible_lines: usize,
    pub wrap: WrapConfig,
    pub glyph_width: f32,
}

impl RowInputs {
    /// Floats compare by their bits, which gives an exact and total comparison.
    fn key(&self) -> (u64, u64, usize, bool, Option<usize>, u32, u32) {
        (
            self.buffer_revision,
            self.fold_revision,
            self.visible_lines,
            self.wrap.enabled,
            self.wrap.wrap_column,
            self.wrap.viewport_width_px.to_bits(),
            self.glyph_width.to_bits(),
        )
    }
}

/// The painted slice of the document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowWindow {
    pub rows: Vec<VisualRow>,
    /// The row index of `rows[0]` in the whole document.
    pub first_row: usize,
    /// How many document lines were laid out for it.
    pub lines_laid_out: usize,
}

/// A running count of rows per visible line. Building it visits every visible line; reading it does not.
#[derive(Debug)]
pub struct VisualRowIndex {
    inputs: RowInputs,
    /// `starts[i]` is the first row of visible line `i`; the last entry is the total.
    starts: Vec<usize>,
}

impl VisualRowIndex {
    pub fn build(inputs: RowInputs, buffer: &TextBuffer, folds: &mut FoldSet) -> Self {
        let mut starts = Vec::with_capacity(inputs.visible_lines + 1);
        let mut total = 0;
        starts.push(total);
        for visible_line in 0..inputs.visible_lines {
            total += match line_at(visible_line, folds) {
                (_, true) => 1,
                (line, false) => {
                    count_visual_rows_for_line(buffer, line, &inputs.wrap, inputs.glyph_width)
                }
            };
            starts.push(total);
        }
        Self { inputs, starts }
    }

    pub fn is_current(&self, inputs: &RowInputs) -> bool {
        self.inputs.key() == inputs.key()
    }

    pub fn total_rows(&self) -> usize {
        self.starts.last().copied().unwrap_or(0)
    }

    /// The visible line that owns `row`.
    fn line_of_row(&self, row: usize) -> usize {
        self.starts.partition_point(|&start| start <= row) - 1
    }

    /// Lays out only the lines that `rows` touches.
    pub fn window(
        &self,
        rows: Range<usize>,
        buffer: &TextBuffer,
        folds: &mut FoldSet,
    ) -> RowWindow {
        let total = self.total_rows();
        let (first_row, end) = (rows.start.min(total), rows.end.min(total));
        if first_row >= end {
            return RowWindow {
                first_row,
                ..RowWindow::default()
            };
        }
        let (first_line, last_line) = (self.line_of_row(first_row), self.line_of_row(end - 1));
        let mut laid_out = Vec::new();
        for visible_line in first_line..=last_line {
            match line_at(visible_line, folds) {
                (line, true) => laid_out.push(VisualRow {
                    logical_line: line,
                    byte_start: buffer.line_to_byte(line).unwrap_or(0),
                    byte_end: buffer
                        .line_to_byte(line + 1)
                        .unwrap_or_else(|| buffer.len_bytes()),
                    wrap_index: 0,
                }),
                (line, false) => laid_out.extend(layout_visual_rows(
                    buffer,
                    line..line + 1,
                    &self.inputs.wrap,
                    self.inputs.glyph_width,
                )),
            }
        }
        // The window may begin and end inside a wrapped line.
        let skipped = first_row - self.starts[first_line];
        RowWindow {
            rows: laid_out
                .into_iter()
                .skip(skipped)
                .take(end - first_row)
                .collect(),
            first_row,
            lines_laid_out: last_line - first_line + 1,
        }
    }
}

/// The buffer line of a visible line, and whether it is the one summary row of a folded region.
fn line_at(visible_line: usize, folds: &mut FoldSet) -> (usize, bool) {
    let line = folds.visible_line_to_buffer_line(visible_line);
    let folded = folds
        .region_starting_at(line)
        .is_some_and(|region| region.folded);
    (line, folded)
}
