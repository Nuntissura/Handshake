//! The rows in view, laid out, and the questions about places in them.

use std::ops::Range;

use handshake_text_heights::Heights;
use handshake_text_look::{Blanks, CurrentLine, Numbers};
use kumihimo_ui::composition::CompositionState;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle, TextRunData};
use kumihimo_ui::text::Text;

use crate::laid::{LaidRow, RowLook};
use crate::row::{Row, Sign};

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
    pub current_line: CurrentLine,
    /// The width of a caret that is a bar.
    pub caret_width: f32,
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
    /// The inlay under the pointer, by its id.
    pub inlay: Option<usize>,
    /// It is the first row of its line.
    pub is_first: bool,
    pub caret: Caret,
    /// The column of the pointer, also where the row has no text: for selecting columns.
    pub column: usize,
}

pub(crate) struct Placed {
    pub laid: LaidRow,
    /// In the part: the left edge of the text without scrolling sideways, and the top of the row.
    pub x: f32,
    pub top: f32,
    pub height: f32,
    room_top: f32,
}

impl Placed {
    pub fn row(&self) -> &Row {
        self.laid.row()
    }

    pub fn end(&self) -> usize {
        self.row().start + self.row().text.len()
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
    /// The number of the last row of the text.
    last_row: usize,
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

    /// Scrolls what is laid out sideways, to bring a caret into view that was not known before.
    pub fn scroll_to_x(&mut self, x: f32) {
        self.scroll_x = x;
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
        self.last_row = last_row;
        let primary = shot.carets.last().copied().filter(|_| shot.composed.composing());
        for row in rows {
            let holds = |caret: &Caret| {
                let end = row.start + row.text.len();
                // The end of a row that goes on is the start of the next one, unless the caret says otherwise.
                let here = row.breaks || row.number == last_row || caret.ends_row;
                (row.start..end).contains(&caret.at) && !(caret.ends_row && caret.at == row.start && row.number > 0)
                    || caret.at == end && here
            };
            let composed = primary.filter(holds).filter(|_| self.composing.is_none());
            if composed.is_some() {
                self.composing = Some(self.placed.len());
            }
            let (room_top, top, height) = shot.heights.place(row.number);
            let y = |at: f64| shot.area.y0 + (at - shot.scroll.1) as f32;
            let row_look = RowLook {
                style: look.style,
                line_height: look.line_height,
                width: None,
                indent: 0.0,
                tab_width: self.glyph * look.tab.max(1) as f32,
                blanks: look.blanks,
            };
            let composed = composed.map(|caret| (caret.at - row.start, shot.composed));
            let laid = LaidRow::lay_out(row, &row_look, composed, text);
            let right = if look.wraps && laid.is_rtl() { (self.room() - laid.width()).max(0.0) } else { 0.0 };
            self.widest = self.widest.max(laid.width());
            let x = shot.area.x0 + self.margin + right;
            self.placed.push(Placed { laid, x, top: y(top), height: height as f32, room_top: y(room_top) });
        }
    }

    /// The row in view that shows this caret, as an index of `placed`.
    pub(crate) fn row_of(&self, caret: Caret) -> Option<usize> {
        let at = self.placed.partition_point(|placed| placed.row().start <= caret.at).checked_sub(1)?;
        let before = at.checked_sub(1).filter(|before| caret.ends_row && self.placed[*before].end() == caret.at);
        let at = before.unwrap_or(at);
        (caret.at <= self.placed[at].end()).then_some(at)
    }

    /// A place of a row, in the part. What stands on the line is as high as the row.
    pub(crate) fn in_part(&self, placed: &Placed, rect: Rect) -> Rect {
        let left = placed.x - self.scroll_x;
        Rect::new(left + rect.x0, placed.top, left + rect.x1, placed.top + placed.height)
    }

    /// Where a caret is drawn, in the part; it can lie beside the area. `None`: its row is not in view.
    pub fn caret(&self, caret: Caret) -> Option<Rect> {
        let placed = &self.placed[self.row_of(caret)?];
        Some(self.in_part(placed, placed.laid.caret(caret.at - placed.row().start, caret.ends_row)?))
    }

    /// Where the input method shows its choices: at the clause it works on, or at the primary caret.
    pub fn typing_place(&self, primary: Caret) -> Option<Rect> {
        let Some(placed) = self.composing() else {
            return self.caret(primary);
        };
        Some(self.in_part(placed, placed.laid.composing()?))
    }

    /// The row with composed text.
    pub(crate) fn composing(&self) -> Option<&Placed> {
        self.composing.map(|at| &self.placed[at]).filter(|placed| placed.laid.is_composing())
    }

    /// The place beside the margin.
    pub fn words(&self) -> Rect {
        Rect { x0: self.area.x0 + self.margin, ..self.area }
    }

    /// The room above a row in view that [`Heights`] left there, for who fills it: the line and the place.
    pub fn rooms(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        let (x, width) = (self.area.x0 + self.margin, self.area.w() - self.margin);
        self.placed.iter().filter(|placed| placed.top > placed.room_top).map(move |placed| {
            (placed.row().line, Rect::xywh(x, placed.room_top, width, placed.top - placed.room_top))
        })
    }

    /// The place behind the end of a line, when that is in view.
    pub fn behind(&self, line: usize) -> Option<Rect> {
        let last = self.placed.iter().rposition(|placed| placed.row().line == line)?;
        let (placed, next) = (&self.placed[last], self.placed.get(last + 1));
        // It goes on under the view.
        if !placed.row().breaks && next.is_none() && placed.row().number < self.last_row {
            return None;
        }
        let x = placed.x - self.scroll_x + placed.laid.end_x();
        Some(Rect::new(x, placed.top, self.area.x1.max(x), placed.top + placed.height))
    }

    /// Where the first letter of a line stands that is not a blank, when that is in view.
    pub fn indent(&self, line: usize) -> Option<Rect> {
        let placed = self.placed.iter().find(|placed| placed.row().line == line && placed.row().first)?;
        let text = &placed.row().text;
        let at = text.len() - text.trim_start().len();
        Some(self.in_part(placed, placed.laid.caret(at, false)?))
    }

    /// Where the signs of a line are pressed, when that is in view.
    pub fn sign(&self, line: usize, sign: Sign) -> Option<Rect> {
        let placed = self.placed.iter().find(|placed| placed.row().line == line && placed.row().first)?;
        let (x, width) = match sign {
            Sign::Bar(_) => (self.area.x0 + self.margin - GAP - 2.0, 7.0),
            Sign::Dot(_) | Sign::Bulb(_) => (self.area.x0, LANE),
        };
        Some(Rect::xywh(x, placed.top, width, placed.height))
    }

    /// What stands at a point of the part. Outside the area it is the nearest row in view. `None` without rows.
    pub fn hit(&self, point: Point) -> Option<Hit> {
        let last = self.placed.len().checked_sub(1)?;
        let at = self.placed.partition_point(|placed| placed.top + placed.height <= point.y).min(last);
        let placed = &self.placed[at];
        // A row has one line, so the height in it does not matter.
        let ((inside, _), on_letter) = placed.laid.hit_letter(Point::new(point.x - placed.x + self.scroll_x, 0.0));
        let ends_row = inside > 0 && inside == placed.row().text.len() && !placed.row().breaks;
        let ends_row = ends_row && self.placed.get(at + 1).is_some_and(|next| next.row().start == placed.end());
        let margin = self.area.x0 + self.margin;
        let in_row = point.y >= placed.top && point.y < placed.top + placed.height;
        let zone = if point.y >= placed.room_top && point.y < placed.top {
            Zone::Above
        } else if point.x >= margin - GAP {
            if on_letter && in_row { Zone::Text } else { Zone::Beside }
        } else if point.x >= margin - GAP - LANE && placed.row().fold.is_some() && in_row {
            Zone::Fold
        } else {
            Zone::Margin
        };
        let inner = Point::new(point.x - placed.x + self.scroll_x, 0.0);
        let under = |(index, rect): (usize, Rect)| {
            (rect.x0 <= inner.x && inner.x < rect.x1).then(|| placed.row().inlays[index].id)
        };
        Some(Hit {
            inlay: placed.laid.inlay_rects().find_map(under).filter(|_| in_row && point.x >= margin),
            zone,
            row: placed.row().number,
            line: placed.row().line,
            is_first: placed.row().first,
            caret: Caret { at: placed.row().start + inside, ends_row },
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
            text.push_str(placed.laid.text());
            let (x, y) = (placed.x - self.scroll_x - self.area.x0, placed.top - self.area.y0);
            for mut run in placed.laid.runs() {
                run.line = line;
                run.range = run.range.start + from..run.range.end + from;
                run.bounds = run.bounds.translate(x, y);
                runs.push(run);
            }
            if !placed.row().breaks {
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
            Some(starts[at] + placed.laid.to_shown(caret.at - placed.row().start))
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
            let length = placed.laid.text().len();
            if at <= length {
                return Some(placed.row().start + placed.laid.from_shown(at));
            }
            at -= length + usize::from(placed.row().breaks);
        }
        None
    }
}
