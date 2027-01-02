//! The rows in view, laid out, and the questions about places in them.

use std::ops::Range;
use std::sync::Arc;

use kumihimo_ui::composition::{CompositionState, Overlay};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paragraph::{Affinity, Caret as Between, Paragraph, ParagraphRequest, RunStyle, Span, TextRunData};
use kumihimo_ui::text::Text;

use crate::heights::Heights;
use crate::row::{Row, Shown};

/// The numbers in the margin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Numbers {
    Off,
    #[default]
    On,
    /// The distance to the line of the caret.
    Relative,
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
    /// Overtyping, and the command mode of Vim.
    Block,
    Under,
}

/// How a view shows its text.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub style: RunStyle,
    pub line_height: f32,
    /// The columns of a tab.
    pub tab: usize,
    pub numbers: Numbers,
    /// Room for the arrows with which lines are folded.
    pub folds: bool,
    /// Vertical lines behind these columns.
    pub rulers: Vec<usize>,
    pub blanks: Blanks,
    /// The line of the caret has a ground of its own.
    pub current_line: bool,
    /// Lines go on in the next row: then nothing scrolls sideways, and lines from right to left stand at the right.
    pub wraps: bool,
}

/// A caret, as a byte of the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caret {
    pub at: usize,
    /// At the end of its row, and not at the start of the next one, which is the same byte.
    pub ends_row: bool,
}

/// What is shown now.
pub struct Shot<'a> {
    /// What the text gets of the part's area, margin included.
    pub area: Rect,
    pub look: &'a Look,
    /// Taken by [`Surface::lay_out`].
    pub rows: Vec<Row>,
    pub heights: &'a Heights,
    /// The lines of the whole document.
    pub lines: usize,
    /// Logical pixels from the left and from the top.
    pub scroll: (f32, f64),
    /// The last one is the primary caret.
    pub carets: Vec<Caret>,
    /// In the order of the text.
    pub selections: Vec<Range<usize>>,
    /// What an input method composes at the primary caret.
    pub composed: &'a CompositionState,
}

/// What stands at a point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    /// On a character.
    Text,
    /// Beside or under the text of the nearest row.
    Beside,
    /// On the numbers or the signs.
    Margin,
    /// On the arrow that folds the line.
    Fold,
    /// In the room above the row.
    Above,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    pub zone: Zone,
    /// The number of the row, and its line.
    pub row: usize,
    pub line: usize,
    pub caret: Caret,
    /// The column of the pointer, also where the row has no text: for selecting columns.
    pub column: usize,
}

pub(crate) struct Placed {
    pub row: Row,
    shown: Shown,
    overlay: Option<Overlay>,
    pub paragraph: Arc<Paragraph>,
    /// In the part: the left edge of the text without scrolling sideways, and the top of the row.
    pub x: f32,
    pub top: f32,
    pub height: f32,
    room_top: f32,
}

impl Placed {
    /// A byte of the row in its paragraph. `start`: the start of a range, which stands behind composed text.
    pub fn inside(&self, at: usize, start: bool) -> usize {
        let at = self.shown.at(at);
        match &self.overlay {
            Some(over) if start && at >= over.preedit.start => at + over.preedit.len(),
            Some(over) => over.from_document(at),
            None => at,
        }
    }

    pub fn range(&self, range: &Range<usize>) -> Range<usize> {
        let from = self.inside(range.start, true);
        from..self.inside(range.end, false).max(from)
    }

    /// The part of `range`, bytes of the document, that is in this row.
    pub fn own(&self, range: &Range<usize>) -> Option<Range<usize>> {
        let (start, end) = (self.row.start, self.end());
        (range.start <= end && range.end >= start).then(|| range.start.max(start) - start..range.end.min(end) - start)
    }

    pub fn end(&self) -> usize {
        self.row.start + self.row.text.len()
    }

    /// The text of its paragraph.
    pub fn words(&self) -> &str {
        self.overlay.as_ref().map_or(&self.shown.text, |overlay| &overlay.text)
    }
}

/// The rows in view. Lay out first, then draw and ask.
#[derive(Default)]
pub struct Surface {
    pub(crate) placed: Vec<Placed>,
    pub(crate) area: Rect,
    /// The width of a character.
    pub(crate) glyph: f32,
    pub(crate) margin: f32,
    pub(crate) scroll_x: f32,
    /// The widest row that was seen.
    widest: f32,
    /// The row in `placed` with the composed text.
    composing: Option<usize>,
}

/// Between the margin and the text, and at the right of the text.
pub(crate) const GAP: f32 = 8.0;
/// For the signs, and for the arrows that fold.
pub(crate) const LANE: f32 = 16.0;
const LEAST_DIGITS: usize = 3;

/// The width of a digit, which is that of every character in a code font.
fn glyph_width(text: &mut Text, look: &Look) -> f32 {
    let request = ParagraphRequest::new("0", look.style, look.line_height);
    let made = text.paragraph(&request).ok();
    let width = made.and_then(|made| Some(made.lines.first()?.cells.first()?.x1));
    width.filter(|width| *width > 0.0).unwrap_or(look.style.size * 0.5)
}

impl Surface {
    /// What wrapping needs before the rows are known: the width of a character, and the width that text has.
    pub fn measure(&mut self, text: &mut Text, look: &Look, area: Rect, lines: usize) -> (f32, f32) {
        let glyph = glyph_width(text, look);
        if glyph != self.glyph {
            self.glyph = glyph;
            self.widest = 0.0;
        }
        let digits = lines.max(1).ilog10() as usize + 1;
        let numbers = match look.numbers {
            Numbers::Off => 0.0,
            _ => LANE + digits.max(LEAST_DIGITS) as f32 * glyph,
        };
        self.margin = numbers + if look.folds { LANE } else { 0.0 } + GAP;
        self.area = area;
        (glyph, self.room())
    }

    /// The width that text has.
    pub fn room(&self) -> f32 {
        (self.area.w() - self.margin - GAP).max(self.glyph.max(1.0))
    }

    /// How wide everything is that was seen, for scrolling sideways.
    pub fn content_width(&self) -> f32 {
        self.widest + 2.0 * self.glyph
    }

    /// Takes the rows of `shot`.
    pub fn lay_out(&mut self, text: &mut Text, shot: &mut Shot<'_>) {
        let look = shot.look;
        self.measure(text, look, shot.area, shot.lines);
        self.scroll_x = if look.wraps { 0.0 } else { shot.scroll.0 };
        self.placed.clear();
        self.composing = None;
        let rows = std::mem::take(&mut shot.rows);
        let last_row = shot.heights.rows().saturating_sub(1);
        let primary = shot.carets.last().copied().filter(|_| shot.composed.composing());
        for row in rows {
            let shown = Shown::of(&row);
            let holds = |caret: &Caret| {
                let end = row.start + row.text.len();
                // The end of a row that goes on is the start of the next one, unless the caret says otherwise.
                let here = row.breaks || row.number == last_row || caret.ends_row;
                (row.start..end).contains(&caret.at) && !(caret.ends_row && caret.at == row.start && row.number > 0)
                    || caret.at == end && here
            };
            let composed = primary.filter(holds).filter(|_| self.composing.is_none());
            let overlay = composed.and_then(|caret| shot.composed.overlay(&shown.text, shown.at(caret.at - row.start)).ok());
            if overlay.is_some() {
                self.composing = Some(self.placed.len());
            }
            let (room_top, top, height) = shot.heights.place(row.number);
            let y = |at: f64| shot.area.y0 + (at - shot.scroll.1) as f32;
            let mut placed = Placed {
                shown,
                overlay,
                paragraph: Arc::default(),
                x: shot.area.x0 + self.margin,
                top: y(top),
                height: height as f32,
                room_top: y(room_top),
                row,
            };
            let styles = placed.row.styles.iter();
            let spans: Vec<Span> = styles.map(|(range, style)| Span { range: placed.range(range), style: *style }).collect();
            let request = ParagraphRequest {
                spans: &spans,
                tab_width: self.glyph * look.tab.max(1) as f32,
                ..ParagraphRequest::new(placed.words(), look.style, look.line_height)
            };
            // A refusal is kept in the diagnostics of `Text`. The row then has no text, but keeps its place.
            let paragraph = text.paragraph(&request).unwrap_or_default();
            if look.wraps && paragraph.lines.first().is_some_and(|line| line.rtl) {
                placed.x += (self.room() - paragraph.width).max(0.0);
            }
            self.widest = self.widest.max(paragraph.width);
            placed.paragraph = paragraph;
            self.placed.push(placed);
        }
    }

    /// The row in view that shows this caret, as an index of `placed`.
    pub(crate) fn row_of(&self, caret: Caret) -> Option<usize> {
        let at = self.placed.partition_point(|placed| placed.row.start <= caret.at).checked_sub(1)?;
        let before = at.checked_sub(1).filter(|before| caret.ends_row && self.placed[*before].end() == caret.at);
        let at = before.unwrap_or(at);
        (caret.at <= self.placed[at].end()).then_some(at)
    }

    /// The x in the part of a byte of a paragraph.
    pub(crate) fn x_of(&self, at: usize, inside: usize, upstream: bool) -> Option<f32> {
        let placed = &self.placed[at];
        let between = if upstream { Between::after(inside) } else { Between::before(inside) };
        Some(placed.x - self.scroll_x + placed.paragraph.caret(between)?.x)
    }

    /// Where a caret is drawn, in the part; it can lie beside the area. `None`: its row is not in view.
    pub fn caret(&self, caret: Caret) -> Option<Rect> {
        let at = self.row_of(caret)?;
        let placed = &self.placed[at];
        let x = self.x_of(at, placed.inside(caret.at - placed.row.start, false), caret.ends_row)?;
        Some(Rect::xywh(x, placed.top, 1.0, placed.height))
    }

    /// Where the input method shows its choices: at the clause it works on, or at the primary caret.
    pub fn typing_place(&self, primary: Caret) -> Option<Rect> {
        let Some((at, preedit, clause)) = self.composing() else {
            return self.caret(primary);
        };
        let x = self.x_of(at, clause.map_or(preedit.end, |clause| clause.start), false)?;
        Some(Rect::xywh(x, self.placed[at].top, 1.0, self.placed[at].height))
    }

    /// The row with composed text, where that is in its paragraph, and the clause or caret in it.
    pub(crate) fn composing(&self) -> Option<(usize, &Range<usize>, Option<&Range<usize>>)> {
        let at = self.composing?;
        let overlay = self.placed[at].overlay.as_ref()?;
        Some((at, &overlay.preedit, overlay.cursor.as_ref()))
    }

    /// The room above a row in view that [`Heights`] left there, for who fills it: the row and the place.
    pub fn rooms(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        let (x, width) = (self.area.x0 + self.margin, self.area.w() - self.margin);
        self.placed.iter().filter(|placed| placed.top > placed.room_top).map(move |placed| {
            (placed.row.number, Rect::xywh(x, placed.room_top, width, placed.top - placed.room_top))
        })
    }

    /// What stands at a point of the part. Outside the area it is the nearest row in view. `None` without rows.
    pub fn hit(&self, point: Point) -> Option<Hit> {
        let last = self.placed.len().checked_sub(1)?;
        let at = self.placed.partition_point(|placed| placed.top + placed.height <= point.y).min(last);
        let placed = &self.placed[at];
        let found = placed.paragraph.hit(Point::new(point.x - placed.x + self.scroll_x, 0.0))?;
        let upstream = found.caret.affinity == Affinity::Upstream;
        let shown = placed.overlay.as_ref().map_or(found.caret.offset, |over| over.to_document(found.caret.offset));
        let inside = placed.shown.back(shown, upstream);
        let ends_row = upstream && inside == placed.row.text.len() && !placed.row.breaks;
        let margin = self.area.x0 + self.margin;
        let in_row = point.y >= placed.top && point.y < placed.top + placed.height;
        let zone = if point.y >= placed.room_top && point.y < placed.top {
            Zone::Above
        } else if point.x >= margin - GAP {
            if found.inside && in_row { Zone::Text } else { Zone::Beside }
        } else if point.x >= margin - GAP - LANE && placed.row.fold.is_some() && in_row {
            Zone::Fold
        } else {
            Zone::Margin
        };
        Some(Hit {
            zone,
            row: placed.row.number,
            line: placed.row.line,
            caret: Caret { at: placed.row.start + inside, ends_row },
            column: ((point.x - margin + self.scroll_x) / self.glyph.max(1.0)).round().max(0.0) as usize,
        })
    }

    /// The text in view and its runs for assistive tools, with bounds from the top left of the area, and the primary
    /// selection in it when its caret is in view.
    pub fn accessible(&self, anchor: usize, caret: Caret) -> (String, Vec<TextRunData>, Option<(usize, usize)>) {
        let mut text = String::new();
        let mut runs: Vec<TextRunData> = Vec::new();
        let mut starts = Vec::new();
        for (line, placed) in self.placed.iter().enumerate() {
            let from = text.len();
            starts.push(from);
            text.push_str(placed.words());
            let (x, y) = (placed.x - self.scroll_x - self.area.x0, placed.top - self.area.y0);
            for mut run in placed.paragraph.text_runs() {
                run.line = line;
                run.range = run.range.start + from..run.range.end + from;
                run.bounds = run.bounds.translate(x, y);
                runs.push(run);
            }
            if !placed.row.breaks {
                continue;
            }
            text.push('\n');
            if let Some(run) = runs.last_mut().filter(|run| run.line == line) {
                run.range.end += 1;
                run.character_lengths.push(1);
                run.character_positions.push(run.bounds.w());
                run.character_widths.push(0.0);
                match run.word_lengths.last_mut().filter(|length| **length < u8::MAX) {
                    Some(length) => *length += 1,
                    None => run.word_lengths.push(1),
                }
            }
        }
        let place = |caret: Caret| {
            let at = self.row_of(caret)?;
            let placed = &self.placed[at];
            Some(starts[at] + placed.inside(caret.at - placed.row.start, false))
        };
        // A selection that begins out of view is told from the edge of the view.
        let edge = if anchor < caret.at { 0 } else { text.len() };
        let anchor = place(Caret { at: anchor, ends_row: false }).unwrap_or(edge);
        let selection = place(caret).map(|focus| (anchor, focus));
        (text, runs, selection)
    }

    /// The byte of the document at a byte of the text that [`Surface::accessible`] gave.
    pub fn from_accessible(&self, mut at: usize) -> Option<usize> {
        for placed in &self.placed {
            let length = placed.words().len();
            if at <= length {
                let shown = placed.overlay.as_ref().map_or(at, |over| over.to_document(at));
                return Some(placed.row.start + placed.shown.back(shown, false));
            }
            at -= length + usize::from(placed.row.breaks);
        }
        None
    }
}
