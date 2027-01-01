//! A CSV or TSV text as a table, without a screen toolkit. The text stays as it is: sorting and filtering only
//! choose which rows are shown, and editing a cell changes the bytes of that cell alone.

mod parse;
mod view;

use std::borrow::Cow;
use std::ops::Range;

pub use view::{Filter, Order, View};

/// The colours of the columns repeat after this many.
pub const COLUMN_COLOURS: usize = 10;

/// The colour of a column, as an index from 0 into the [`COLUMN_COLOURS`] of the theme.
pub fn column_colour(column: usize) -> usize {
    column % COLUMN_COLOURS
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    text: String,
    delimiter: char,
    /// Where each cell starts and ends in the text, with its quotes.
    cells: Vec<(u32, u32)>,
    /// The number of cells before each row, and after the last one.
    rows: Vec<u32>,
    columns: usize,
}

/// A change of the text: these bytes become this text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub range: Range<usize>,
    pub new: String,
}

/// The delimiter for a file with this ending: a tab for `.tsv` and `.tab`, otherwise the one that divides the
/// first rows best.
pub fn delimiter_of(extension: &str, text: &str) -> char {
    if extension.eq_ignore_ascii_case("tsv") || extension.eq_ignore_ascii_case("tab") {
        return '\t';
    }
    parse::guess(text)
}

impl Table {
    /// The error is a sentence for the person. `delimiter` is an ASCII character.
    pub fn read(text: String, delimiter: char) -> Result<Self, String> {
        if u32::try_from(text.len()).is_err() {
            return Err("This file is too large to show as a table.".to_owned());
        }
        if !delimiter.is_ascii() || matches!(delimiter, '"' | '\n' | '\r') {
            return Err("This character cannot divide the columns.".to_owned());
        }
        let (cells, rows) = parse::cells(&text, delimiter);
        let columns = rows.windows(2).map(|row| (row[1] - row[0]) as usize).max().unwrap_or(0);
        Ok(Self { text, delimiter, cells, rows, columns })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn delimiter(&self) -> char {
        self.delimiter
    }

    pub fn row_count(&self) -> usize {
        self.rows.len() - 1
    }

    /// The columns of the longest row.
    pub fn column_count(&self) -> usize {
        self.columns
    }

    fn row(&self, row: usize) -> &[(u32, u32)] {
        match (self.rows.get(row), self.rows.get(row + 1)) {
            (Some(start), Some(end)) => &self.cells[*start as usize..*end as usize],
            _ => &[],
        }
    }

    /// The bytes of each cell of a row, for the colours in the text. Cell `n` belongs to column `n`.
    pub fn ranges(&self, row: usize) -> impl Iterator<Item = Range<usize>> + '_ {
        self.row(row).iter().map(|(start, end)| *start as usize..*end as usize)
    }

    /// What a cell says, without quotes. Empty for a column that the row does not have.
    pub fn value(&self, row: usize, column: usize) -> Cow<'_, str> {
        let Some((start, end)) = self.row(row).get(column) else { return Cow::Borrowed("") };
        parse::value(&self.text[*start as usize..*end as usize])
    }

    /// The row and column at a byte of the text. A delimiter belongs to the cell before it.
    pub fn at(&self, offset: usize) -> Option<(usize, usize)> {
        let cell = self.cells.partition_point(|(start, _)| *start as usize <= offset).checked_sub(1)?;
        let row = self.rows.partition_point(|first| *first as usize <= cell) - 1;
        Some((row, cell - self.rows[row] as usize))
    }

    /// Rows with another number of cells than the first one.
    pub fn uneven_rows(&self) -> impl Iterator<Item = usize> + '_ {
        let expected = self.row(0).len();
        (0..self.row_count()).filter(move |row| self.row(*row).len() != expected)
    }

    /// Writes `value` in a cell. Gives the change for the document and the table after it; the table itself
    /// stays as it is. A row that is too short gets the missing delimiters. `None` when the row is not there
    /// or nothing changes. An error when another cell would change too; then nothing should be written.
    pub fn edit(&self, row: usize, column: usize, value: &str) -> Result<Option<(Edit, Self)>, String> {
        let cells = self.row(row);
        let Some(last) = cells.last() else { return Ok(None) };
        let edit = match cells.get(column) {
            Some((start, end)) => {
                let range = *start as usize..*end as usize;
                let old = &self.text[range.clone()];
                if parse::value(old) == value {
                    return Ok(None);
                }
                // A cell that had quotes keeps them. A row of one empty cell needs them to stay a row.
                let quoted = parse::is_quoted(old) || (value.is_empty() && cells.len() == 1);
                Edit { new: parse::written(value, self.delimiter, quoted), range }
            }
            None if value.is_empty() => return Ok(None),
            None => {
                let end = last.1 as usize;
                let mut new = self.delimiter.to_string().repeat(column + 1 - cells.len());
                new.push_str(&parse::written(value, self.delimiter, false));
                Edit { range: end..end, new }
            }
        };
        let mut text = String::with_capacity(self.text.len() + edit.new.len());
        text.push_str(&self.text[..edit.range.start]);
        text.push_str(&edit.new);
        text.push_str(&self.text[edit.range.end..]);
        let after = Self::read(text, self.delimiter)?;
        if after.differs_only_at(self, row, column, value, &edit) {
            Ok(Some((edit, after)))
        } else {
            Err("This value would change other cells, because the quotes in this file are not closed.".to_owned())
        }
    }

    /// Every other cell has the same bytes as in `before`, and this one says `value`.
    fn differs_only_at(&self, before: &Self, row: usize, column: usize, value: &str, edit: &Edit) -> bool {
        if self.rows.len() != before.rows.len() || self.value(row, column) != value {
            return false;
        }
        let (old, new) = (before.row(row).len(), self.row(row).len());
        if new != old.max(column + 1) {
            return false;
        }
        let first = before.rows[row] as usize;
        // The cells before the edited one, or before the added ones, and the cells after them.
        let kept = first + column.min(old);
        let (rest_before, rest_after) = (first + (column + 1).min(old), first + column + 1);
        let moved = |at: u32| at as usize - edit.range.end + edit.range.start + edit.new.len();
        self.cells[..kept] == before.cells[..kept]
            && self.cells.len() - rest_after == before.cells.len() - rest_before
            && self.cells[rest_after..]
                .iter()
                .zip(&before.cells[rest_before..])
                .all(|(new, old)| new.0 as usize == moved(old.0) && new.1 as usize == moved(old.1))
    }
}
