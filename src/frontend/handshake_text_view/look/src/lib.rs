//! What a person can choose about the look of a text, as plain data.

use std::time::Duration;

/// The numbers in the margin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Numbers {
    Off,
    #[default]
    On,
    /// The distance to the line of the caret.
    Relative,
    /// Every tenth line, and that of the caret.
    Tenth,
}

/// Which blanks are visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Blanks {
    None,
    /// All but a single space between two words.
    Boundary,
    #[default]
    Selection,
    Trailing,
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaretShape {
    #[default]
    Bar,
    ThinBar,
    Block,
    /// Only the edge of a block.
    Frame,
    Under,
    ThinUnder,
}

/// Where the line of the caret has a ground of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CurrentLine {
    None,
    Margin,
    #[default]
    Text,
    All,
}

/// Where long lines go on in the next row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Wrap {
    #[default]
    Off,
    /// At the edge of the view.
    Window,
    /// Behind this column.
    Column(usize),
    /// Behind this column, or at the edge of a narrower view.
    Bounded(usize),
}

/// When the brackets that belong together are marked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pairs {
    Never,
    /// When the caret touches one of them.
    Near,
    /// Also the pair around the caret.
    #[default]
    Always,
}

/// The smallest and the largest letters, in logical pixels.
pub const SIZES: std::ops::RangeInclusive<f32> = 6.0..=100.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// The size of the letters in logical pixels.
    pub size: f32,
    pub bold: bool,
    /// 0 fits it to the letters, a number under 8 is that many times their size, and a larger one is logical pixels.
    pub line_height: f32,
    pub numbers: Numbers,
    /// The arrows beside lines that can be folded.
    pub folds: bool,
    pub current_line: CurrentLine,
    /// Vertical lines behind these columns.
    pub rulers: Vec<usize>,
    pub blanks: Blanks,
    /// Vertical lines at the indents.
    pub guides: bool,
    /// The one around the caret stands out.
    pub active_guide: bool,
    pub wrap: Wrap,
    /// The last line can be scrolled up to the top.
    pub beyond_last: bool,
    pub pairs: Pairs,
    /// Brackets have a colour for how deep they are.
    pub bracket_colors: bool,
    /// The other places with the selected text, or with the word at the caret, are marked.
    pub same_words: bool,
    /// Selected text can be dragged to another place, or copied there with Ctrl.
    pub drag_text: bool,
    pub caret: CaretShape,
    /// While typing replaces text.
    pub overtype_caret: CaretShape,
    /// The width of the bar in logical pixels; 0 for the usual one.
    pub caret_width: f32,
    pub blinks: bool,
    /// The wheel scrolls this many times as far.
    pub wheel: f32,
    /// Ctrl and the wheel change the size of the letters.
    pub wheel_zoom: bool,
    /// While Alt is down the wheel scrolls this many times as far again.
    pub fast_wheel: f32,
    /// What is under the pointer is explained when it rests there.
    pub explains: bool,
    /// How long it rests before that.
    pub rest: Duration,
    /// Ctrl and a click add a cursor, and Alt and a click follow what is there, instead of the other way round.
    pub ctrl_adds: bool,
    /// Copy and cut take the whole line when nothing is selected.
    pub copies_line: bool,
    /// The right button opens a menu.
    pub has_menu: bool,
    /// So many rows stay in sight above and below the caret when it moves.
    pub around_caret: usize,
    /// Dragging selects a block, as with Shift and Alt.
    pub selects_block: bool,
    /// Without the keyboard the line of the caret has no ground.
    pub line_when_focused: bool,
    /// The bars for scrolling down and sideways are shown.
    pub bars: [bool; 2],
    /// Enter takes what is chosen in a list of suggestions, as Tab does.
    pub enter_accepts: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            size: 14.0,
            bold: false,
            line_height: 0.0,
            numbers: Numbers::On,
            folds: true,
            current_line: CurrentLine::Text,
            rulers: Vec::new(),
            blanks: Blanks::Selection,
            guides: true,
            active_guide: true,
            wrap: Wrap::Off,
            beyond_last: true,
            pairs: Pairs::Always,
            bracket_colors: true,
            same_words: true,
            drag_text: true,
            caret: CaretShape::Bar,
            overtype_caret: CaretShape::Block,
            caret_width: 0.0,
            blinks: true,
            wheel: 1.0,
            wheel_zoom: false,
            fast_wheel: 5.0,
            explains: true,
            rest: Duration::from_millis(300),
            ctrl_adds: false,
            copies_line: true,
            has_menu: true,
            around_caret: 0,
            selects_block: false,
            line_when_focused: false,
            bars: [true, true],
            enter_accepts: true,
        }
    }
}

impl Options {
    /// The height of a line for letters of this size, in logical pixels.
    pub fn line_height_of(&self, size: f32) -> f32 {
        let height = match self.line_height {
            none if none <= 0.0 => size * 1.43,
            times if times < 8.0 => size * times,
            pixels => pixels,
        };
        height.round().max(size.ceil())
    }
}
