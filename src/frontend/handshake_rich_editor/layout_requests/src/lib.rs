//! What the note editor asks of a laid-out page, as plain numbers in one coordinate system (y grows
//! downwards). An offset counts every character and every inline atom as one.

mod text_box;

pub use text_box::{place_at, step_line, TextBox};

/// A rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Area {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// One painted line of a text block. `edges` holds the x of the caret before each glyph of the line and
/// after the last one (so it is never empty); `first` is the index of its first glyph in the block.
#[derive(Clone, Debug, PartialEq)]
pub struct LineBox {
    pub first: usize,
    pub top: f32,
    pub bottom: f32,
    pub edges: Vec<f32>,
}

/// A piece of a block with its number of painted glyphs and of caret offsets. They differ only for an
/// inline atom, whose label has many glyphs while the document counts it as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineSpan {
    pub glyphs: usize,
    pub offsets: usize,
}

/// A caret place inside one text block. The end of a wrapped line and the start of the next line are the
/// same offset; `next_line` says that the caret is shown at the start of the next line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub offset: usize,
    pub next_line: bool,
}

/// Where the caret arrives after one line up or down, and the x it keeps aiming at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineStep {
    pub area: usize,
    pub place: Place,
    pub goal_x: f32,
}
