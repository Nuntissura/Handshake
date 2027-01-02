//! Which rows a wrapped, folded document has. An edit lays out only the lines it changed.

use std::collections::BTreeMap;
use std::ops::Range;

use handshake_code_structure::folding::FoldSet;
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::word_wrap::{
    count_visual_rows_for_line, layout_visual_rows, VisualRow, WrapConfig,
};

/// Lines compared at once when looking for the place of an edit.
const COMPARED_LINES: usize = 1024;
/// Lines whose row counts are kept together. Inserting a line moves the counts of one block only.
const BLOCK_LINES: usize = 512;

/// Everything the row count depends on, except the folds.
#[derive(Clone, Copy, Debug)]
pub struct RowInputs {
    pub buffer_revision: u64,
    pub wrap: WrapConfig,
    pub glyph_width: f32,
}

impl RowInputs {
    /// The characters that fit in a row, or `None` without word wrap. The rows depend on nothing else, so a change of
    /// the width by less than a character keeps them.
    pub fn columns(&self) -> Option<usize> {
        self.wrap.wrap_columns(self.glyph_width)
    }

    fn count(&self, buffer: &TextBuffer, line: usize) -> usize {
        count_visual_rows_for_line(buffer, line, &self.wrap, self.glyph_width)
    }

    /// The rows of every line. Only a line that may be longer than a row is read.
    fn count_all(&self, buffer: &TextBuffer) -> Vec<usize> {
        let lines = buffer.len_lines();
        let Some(columns) = self.columns() else {
            return vec![1; lines];
        };
        let mut start = 0;
        (0..lines)
            .map(|line| {
                let end = buffer.line_to_byte(line + 1).unwrap_or_else(|| buffer.len_bytes());
                let bytes = end - std::mem::replace(&mut start, end);
                // A character is at least one byte.
                if bytes <= columns {
                    1
                } else {
                    self.count(buffer, line)
                }
            })
            .collect()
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

/// A folded region: its lines show as the one summary row `row`.
#[derive(Debug)]
struct Folded {
    lines: Range<usize>,
    row: usize,
    /// Rows hidden by this region and all regions above it.
    hidden_rows: usize,
}

/// The rows of every line as if nothing is folded, and the folded regions on top of that.
pub struct VisualRowIndex {
    inputs: RowInputs,
    /// The text that was counted. A copy shares its storage with the document.
    text: TextBuffer,
    lines: LineRows,
    folded: Vec<Folded>,
    folds_current: bool,
}

impl VisualRowIndex {
    pub fn build(inputs: RowInputs, buffer: &TextBuffer, folds: &FoldSet) -> Self {
        let mut index = Self {
            inputs,
            text: buffer.clone(),
            lines: LineRows::new(inputs.count_all(buffer)),
            folded: Vec::new(),
            folds_current: false,
        };
        index.place_folds(folds);
        index
    }

    /// Follows the document. Returns how many lines were laid out for it.
    pub fn update(&mut self, inputs: RowInputs, buffer: &TextBuffer, folds: &FoldSet) -> usize {
        if self.inputs.columns() != inputs.columns() {
            *self = Self::build(inputs, buffer, folds);
            return buffer.len_lines();
        }
        let mut laid_out = 0;
        if self.inputs.buffer_revision != inputs.buffer_revision {
            let (old, new) = changed_lines(&self.text, buffer);
            if old.len() == new.len() {
                for line in new {
                    if !same_lines(&self.text, line..line + 1, buffer, line..line + 1) {
                        self.lines
                            .replace(line..line + 1, vec![inputs.count(buffer, line)]);
                        laid_out += 1;
                    }
                }
            } else {
                laid_out = new.len();
                let counted = new.map(|line| inputs.count(buffer, line)).collect();
                self.lines.replace(old, counted);
            }
            self.text = buffer.clone();
            self.inputs = inputs;
            self.folds_current = false;
        }
        if !self.folds_current {
            self.place_folds(folds);
        }
        laid_out
    }

    /// The host folded or unfolded something; the next update reads the folds again.
    pub fn folds_changed(&mut self) {
        self.folds_current = false;
    }

    fn place_folds(&mut self, folds: &FoldSet) {
        let line_count = self.text.len_lines();
        // By first line, the longest region first: an outer fold hides the folds inside it.
        let mut regions = BTreeMap::new();
        for region in folds.folded_regions() {
            let end = (region.end_line + 1).min(line_count);
            if region.start_line < end {
                let longest = regions.entry(region.start_line).or_insert(end);
                *longest = end.max(*longest);
            }
        }
        self.folded.clear();
        let mut hidden_rows = 0;
        for (start, end) in regions {
            if self
                .folded
                .last()
                .is_some_and(|outer| start < outer.lines.end)
            {
                continue;
            }
            let first = self.lines.rows_before(start);
            let row = first - hidden_rows;
            hidden_rows += self.lines.rows_before(end) - first - 1;
            self.folded.push(Folded {
                lines: start..end,
                row,
                hidden_rows,
            });
        }
        self.folds_current = true;
    }

    /// The revision of the text that the rows belong to.
    pub fn revision(&self) -> u64 {
        self.inputs.buffer_revision
    }

    /// The row with this number, or `None` behind the last one. `buffer` is the text of the last update.
    pub fn row(&self, number: usize, buffer: &TextBuffer) -> Option<VisualRow> {
        self.window(number..number + 1, buffer).rows.pop()
    }

    pub fn total_rows(&self) -> usize {
        self.lines.total() - self.folded.last().map_or(0, |fold| fold.hidden_rows)
    }

    /// The row that shows byte `at`. A folded region shows all of its text in one row. `buffer` is the text of the
    /// last update.
    pub fn row_of(&self, at: usize, buffer: &TextBuffer) -> usize {
        let line = buffer.byte_to_line(at.min(buffer.len_bytes())).unwrap_or(0);
        let above = self.folded.partition_point(|fold| fold.lines.start <= line);
        let hidden_rows = match above.checked_sub(1).map(|index| &self.folded[index]) {
            Some(fold) if fold.lines.contains(&line) => return fold.row,
            Some(fold) => fold.hidden_rows,
            None => 0,
        };
        let rows = layout_visual_rows(
            buffer,
            line..line + 1,
            &self.inputs.wrap,
            self.inputs.glyph_width,
        );
        let inside = rows
            .iter()
            .rposition(|row| row.byte_start <= at)
            .unwrap_or(0);
        self.lines.rows_before(line) - hidden_rows + inside
    }

    /// The line that owns `row`, and how many rows of that line come before it.
    fn line_of_row(&self, row: usize) -> (usize, usize) {
        let above = self.folded.partition_point(|fold| fold.row <= row);
        match above.checked_sub(1).map(|index| &self.folded[index]) {
            Some(fold) if fold.row == row => (fold.lines.start, 0),
            Some(fold) => self.lines.line_of_row(row + fold.hidden_rows),
            None => self.lines.line_of_row(row),
        }
    }

    /// Lays out only the lines that `rows` touches. `buffer` is the text of the last update.
    pub fn window(&self, rows: Range<usize>, buffer: &TextBuffer) -> RowWindow {
        let total = self.total_rows();
        let (first_row, end) = (rows.start.min(total), rows.end.min(total));
        let mut window = RowWindow {
            first_row,
            ..RowWindow::default()
        };
        if first_row >= end {
            return window;
        }
        let wanted = end - first_row;
        let (mut line, mut skipped) = self.line_of_row(first_row);
        while window.rows.len() < wanted && line < buffer.len_lines() {
            let at = self.folded.partition_point(|fold| fold.lines.start < line);
            match self.folded.get(at).filter(|fold| fold.lines.start == line) {
                Some(fold) => {
                    window.rows.push(VisualRow {
                        logical_line: line,
                        byte_start: buffer.line_to_byte(line).unwrap_or(0),
                        byte_end: buffer
                            .line_to_byte(line + 1)
                            .unwrap_or_else(|| buffer.len_bytes()),
                        wrap_index: 0,
                    });
                    line = fold.lines.end;
                }
                None => {
                    let laid_out = layout_visual_rows(
                        buffer,
                        line..line + 1,
                        &self.inputs.wrap,
                        self.inputs.glyph_width,
                    );
                    window.rows.extend(laid_out.into_iter().skip(skipped));
                    line += 1;
                }
            }
            // Only the first line can begin above the window.
            skipped = 0;
            window.lines_laid_out += 1;
        }
        window.rows.truncate(wanted);
        window
    }
}

fn same_lines(old: &TextBuffer, a: Range<usize>, new: &TextBuffer, b: Range<usize>) -> bool {
    old.slice_to_string(a) == new.slice_to_string(b)
}

/// The smallest run of lines outside which both texts are equal, in the old and in the new text.
fn changed_lines(old: &TextBuffer, new: &TextBuffer) -> (Range<usize>, Range<usize>) {
    let (old_len, new_len) = (old.len_lines(), new.len_lines());
    let equal_run = |limit: usize, same: &dyn Fn(usize, usize) -> bool| {
        let mut done = 0;
        let mut step = COMPARED_LINES;
        while done < limit {
            let next = step.min(limit - done);
            if same(done, next) {
                done += next;
            } else if step == 1 {
                break;
            } else {
                step = (step / 4).max(1);
            }
        }
        done
    };
    let shorter = old_len.min(new_len);
    let start = equal_run(shorter, &|done, next| {
        same_lines(old, done..done + next, new, done..done + next)
    });
    let tail = equal_run(shorter - start, &|done, next| {
        let (a, b) = (old_len - done, new_len - done);
        same_lines(old, a - next..a, new, b - next..b)
    });
    (start..old_len - tail, start..new_len - tail)
}

/// Row counts per line, in blocks that know their sum.
struct LineRows {
    blocks: Vec<Block>,
}

struct Block {
    rows: Vec<usize>,
    total: usize,
}

impl Block {
    fn split(rows: &[usize]) -> Vec<Self> {
        rows.chunks(BLOCK_LINES)
            .map(|rows| Self {
                rows: rows.to_vec(),
                total: rows.iter().sum(),
            })
            .collect()
    }
}

impl LineRows {
    fn new(rows: Vec<usize>) -> Self {
        Self {
            blocks: Block::split(&rows),
        }
    }

    fn total(&self) -> usize {
        self.blocks.iter().map(|block| block.total).sum()
    }

    /// The block that holds `line` and the place in it. The end of the document is the end of the last block.
    fn locate(&self, line: usize) -> (usize, usize) {
        let mut rest = line;
        for (index, block) in self.blocks.iter().enumerate() {
            if rest < block.rows.len() || index + 1 == self.blocks.len() {
                return (index, rest.min(block.rows.len()));
            }
            rest -= block.rows.len();
        }
        (0, 0)
    }

    fn rows_before(&self, line: usize) -> usize {
        let (at, rest) = self.locate(line);
        let whole: usize = self.blocks[..at].iter().map(|block| block.total).sum();
        whole
            + self
                .blocks
                .get(at)
                .map_or(0, |block| block.rows[..rest].iter().sum())
    }

    fn line_of_row(&self, row: usize) -> (usize, usize) {
        let (mut line, mut rest) = (0, row);
        for block in &self.blocks {
            if rest >= block.total {
                rest -= block.total;
                line += block.rows.len();
                continue;
            }
            for &rows in &block.rows {
                if rest < rows {
                    return (line, rest);
                }
                rest -= rows;
                line += 1;
            }
        }
        (line, rest)
    }

    fn replace(&mut self, lines: Range<usize>, rows: Vec<usize>) {
        if self.blocks.is_empty() {
            self.blocks = Block::split(&rows);
            return;
        }
        let (first, from) = self.locate(lines.start);
        let (last, to) = self.locate(lines.end);
        let mut joined = self.blocks[first].rows[..from].to_vec();
        joined.extend(rows);
        joined.extend_from_slice(&self.blocks[last].rows[to..]);
        let replacement = if joined.len() > 2 * BLOCK_LINES {
            Block::split(&joined)
        } else if joined.is_empty() {
            Vec::new()
        } else {
            vec![Block {
                total: joined.iter().sum(),
                rows: joined,
            }]
        };
        self.blocks.splice(first..=last, replacement);
    }
}
