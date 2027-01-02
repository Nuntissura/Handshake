//! One row of a text as it is given to be drawn.

use std::ops::Range;

use kumihimo_ui::geom::Rgba8;
use kumihimo_ui::paragraph::RunStyle;

/// What a mark looks like.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MarkLook {
    /// A ground behind the text.
    Fill(Rgba8),
    /// A thin frame around the text.
    Frame(Rgba8),
    /// A wavy line under the text.
    Wave(Rgba8),
    /// A straight line under the text.
    Under(Rgba8),
    /// A line through the text.
    Strike(Rgba8),
}

/// Something that is marked in a row, by bytes of its text. An empty range marks one character's width.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub range: Range<usize>,
    pub look: MarkLook,
}

/// A sign in the margin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sign {
    /// For example a breakpoint.
    Dot(Rgba8),
    /// For example a changed line.
    Bar(Rgba8),
}

/// A part of the text that is shown as something else, or not at all when `shown` is empty.
#[derive(Clone, Debug, PartialEq)]
pub struct Instead {
    pub range: Range<usize>,
    pub shown: String,
}

/// One row on the screen. All ranges are bytes of `text`, in order and without overlap, except those of `marks`.
#[derive(Clone, Debug, Default)]
pub struct Row {
    /// Its number in the whole text.
    pub number: usize,
    /// The line it shows, counted from 0.
    pub line: usize,
    /// It is the first row of its line, so that the margin has the number.
    pub first: bool,
    /// Where `text` begins in the document, in bytes.
    pub start: usize,
    /// Without the line break.
    pub text: String,
    /// A line break follows it. Otherwise the line goes on in the next row, or the document ends.
    pub breaks: bool,
    pub colors: Vec<(Range<usize>, Rgba8)>,
    /// Text in another size or weight, for example a heading.
    pub styles: Vec<(Range<usize>, RunStyle)>,
    pub instead: Vec<Instead>,
    pub marks: Vec<Mark>,
    pub signs: Vec<Sign>,
    /// Behind the whole row.
    pub ground: Option<Rgba8>,
    /// Whether lines can be folded here, and whether they are.
    pub fold: Option<bool>,
    /// Vertical lines at the indents before the text, and the one that the caret is in.
    pub guides: usize,
    pub guide: Option<usize>,
}

/// Longest text of a row that is shown, in bytes. What follows is there, but not drawn.
const LONGEST: usize = 10_000;

/// The text as shown, and how its bytes lie in the text of the row.
#[derive(Clone, Debug, Default)]
pub(crate) struct Shown {
    pub text: String,
    /// What is shown as something else: in the row, and as shown.
    pieces: Vec<(Range<usize>, Range<usize>)>,
}

impl Shown {
    pub fn of(row: &Row) -> Self {
        let mut end = row.text.len();
        if end > LONGEST {
            end = LONGEST;
            while !row.text.is_char_boundary(end) {
                end -= 1;
            }
        }
        let mut made = Self::default();
        let mut at = 0;
        for Instead { range, shown } in &row.instead {
            // What does not fit in the text is left out: the rest is still right.
            if range.start < at || range.end > end || range.start > range.end {
                continue;
            }
            let Some(before) = row.text.get(at..range.start) else { continue };
            if !row.text.is_char_boundary(range.end) {
                continue;
            }
            made.text.push_str(before);
            made.put(range.clone(), shown);
            at = range.end;
        }
        made.text.push_str(&row.text[at..end]);
        if end < row.text.len() {
            made.put(end..row.text.len(), "\u{2026}");
        }
        made
    }

    fn put(&mut self, range: Range<usize>, shown: &str) {
        let from = self.text.len();
        self.text.push_str(shown);
        self.pieces.push((range, from..self.text.len()));
    }

    /// Where byte `at` of the row is shown.
    pub fn at(&self, at: usize) -> usize {
        let next = self.pieces.partition_point(|(own, _)| own.end <= at);
        let shown = match self.pieces.get(next) {
            Some((own, shown)) if own.start < at => shown.start,
            _ => match next.checked_sub(1).map(|last| &self.pieces[last]) {
                Some((own, shown)) => shown.end + (at - own.end),
                None => at,
            },
        };
        shown.min(self.text.len())
    }

    /// The byte of the row that is shown at `at`. `before`: the place belongs to the character before it, which
    /// matters beside something hidden.
    pub fn back(&self, at: usize, before: bool) -> usize {
        let next = self.pieces.partition_point(|(_, shown)| shown.end < at || !before && shown.end == at);
        if let Some((own, shown)) = self.pieces.get(next).filter(|(_, shown)| shown.start <= at) {
            return if at == shown.end && !shown.is_empty() { own.end } else { own.start };
        }
        match next.checked_sub(1).map(|last| &self.pieces[last]) {
            Some((own, shown)) => own.end + (at - shown.end),
            None => at,
        }
    }
}
