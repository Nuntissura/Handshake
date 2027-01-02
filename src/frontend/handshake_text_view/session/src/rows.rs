use std::ops::Range;

/// One row on the screen: a line, or a piece of a line that wraps. For text in letters of one width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Its number among all rows.
    pub number: usize,
    /// The line of the document, from 0.
    pub line: usize,
    /// It is the start of the line: here stands the line number.
    pub is_first: bool,
    /// Its bytes in the document, without the line break.
    pub range: Range<usize>,
    pub text: String,
    /// The line goes on in the next row.
    pub goes_on: bool,
    /// `Some(true)` for a line whose region is folded, `Some(false)` for one that can be.
    pub fold: Option<bool>,
}
