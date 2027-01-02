//! One row, laid out: a line of code, or a whole paragraph of a note that wraps inside the row.

use std::ops::Range;
use std::sync::Arc;

use handshake_text_look::Blanks;
use kumihimo_ui::composition::{CompositionState, Overlay};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{Border, DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::{Affinity, Caret as Between, Paragraph, ParagraphRequest, RunStyle, Span, TextRunData};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::ColorToken;

use crate::row::{recolor, MarkLook, Row, Shown};

/// How a row is laid out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowLook {
    pub style: RunStyle,
    /// The height of a line of `style`. Larger text makes its line higher.
    pub line_height: f32,
    /// Lines wrap between words at this width, which does not count the indent. `None`: the row is one line.
    pub width: Option<f32>,
    /// From the left edge of the row to its text.
    pub indent: f32,
    pub tab_width: f32,
    pub blanks: Blanks,
}

/// The width of a selected line break.
const BREAK: f32 = 6.0;

/// A row, laid out. Bytes are those of [`Row::text`]; places are from the top left corner of the row, indent included.
///
/// A place at the end of a line that goes on is the same byte as the start of the next line: `ends_line` is true for
/// the first of the two.
pub struct LaidRow {
    row: Row,
    shown: Shown,
    overlay: Option<Overlay>,
    paragraph: Arc<Paragraph>,
    indent: f32,
    blanks: Blanks,
}

impl LaidRow {
    /// `composed`: what an input method composes, and at which byte of the row.
    pub fn lay_out(row: Row, look: &RowLook, composed: Option<(usize, &CompositionState)>, text: &mut Text) -> Self {
        let shown = Shown::of(&row);
        let composed = composed.filter(|(_, state)| state.composing());
        let overlay = composed.and_then(|(at, state)| state.overlay(&shown.text, shown.at(at, false)).ok());
        let mut made = Self { row, shown, overlay, paragraph: Arc::default(), indent: look.indent, blanks: look.blanks };
        let styles = made.row.styles.iter();
        let spans = styles.map(|(range, style)| Span { range: made.range(range), style: *style });
        let spans: Vec<Span> = spans.filter(|span| !span.range.is_empty()).collect();
        let request = ParagraphRequest {
            spans: &spans,
            wrap_width: look.width,
            tab_width: look.tab_width,
            ..ParagraphRequest::new(made.text(), look.style, look.line_height)
        };
        // A refusal is kept in the diagnostics of `Text`. The row then has no text, but keeps its place.
        made.paragraph = text.paragraph(&request).unwrap_or_default();
        made
    }

    pub fn row(&self) -> &Row {
        &self.row
    }

    pub fn height(&self) -> f32 {
        self.paragraph.height
    }

    /// The width of the text, without the indent.
    pub fn width(&self) -> f32 {
        self.paragraph.width
    }

    /// The lines on the screen that it has.
    pub fn lines(&self) -> usize {
        self.paragraph.lines.len()
    }

    /// The first line goes from right to left.
    pub fn is_rtl(&self) -> bool {
        self.paragraph.lines.first().is_some_and(|line| line.rtl)
    }

    /// The baseline of the first line, for something that stands beside it.
    pub fn baseline(&self) -> f32 {
        self.paragraph.lines.first().map_or(0.0, |line| line.baseline)
    }

    /// The text as shown, for assistive tools: with composed text, and without what is hidden.
    pub fn text(&self) -> &str {
        self.overlay.as_ref().map_or(&self.shown.text, |overlay| &overlay.text)
    }

    /// The runs of [`Self::text`].
    pub fn runs(&self) -> Vec<TextRunData> {
        let mut runs = self.paragraph.text_runs();
        for run in &mut runs {
            run.bounds = run.bounds.translate(self.indent, 0.0);
        }
        runs
    }

    /// Where a byte of the row is in [`Self::text`].
    pub fn to_shown(&self, at: usize) -> usize {
        self.inside(at, false)
    }

    /// The byte of the row at a byte of [`Self::text`].
    pub fn from_shown(&self, at: usize) -> usize {
        self.back(Between::before(at))
    }

    /// `start`: the start of a range, which stands behind composed text.
    fn inside(&self, at: usize, start: bool) -> usize {
        self.composed(self.shown.at(at, start), start)
    }

    /// A place in the text as shown, with what is composed in it.
    fn composed(&self, at: usize, start: bool) -> usize {
        match &self.overlay {
            Some(over) if start && at >= over.preedit.start => at + over.preedit.len(),
            Some(over) => over.from_document(at),
            None => at,
        }
    }

    fn range(&self, range: &Range<usize>) -> Range<usize> {
        let from = self.inside(range.start, true);
        from..self.inside(range.end, false).max(from)
    }

    fn back(&self, place: Between) -> usize {
        let at = self.overlay.as_ref().map_or(place.offset, |over| over.to_document(place.offset));
        self.shown.back(at, place.affinity == Affinity::Upstream)
    }

    fn between(&self, at: usize, ends_line: bool) -> Between {
        let inside = self.inside(at, false);
        if ends_line { Between::after(inside) } else { Between::before(inside) }
    }

    /// A place of the paragraph as a byte, and whether it is at the end of a line that goes on.
    fn place(&self, place: Between) -> (usize, bool) {
        let upstream = place.affinity == Affinity::Upstream;
        let mut lines = self.paragraph.lines.iter();
        let goes_on = lines.any(|line| line.range.start == place.offset && place.offset > 0);
        (self.back(place), upstream && goes_on)
    }

    /// Where a caret is drawn.
    pub fn caret(&self, at: usize, ends_line: bool) -> Option<Rect> {
        self.caret_at(self.between(at, ends_line))
    }

    fn caret_at(&self, place: Between) -> Option<Rect> {
        let place = self.paragraph.caret(place)?;
        Some(Rect::xywh(self.indent + place.x, place.top, 1.0, place.height))
    }

    /// The letter that a caret stands before, for a caret that covers it. At the end of a line there is none.
    pub fn letter(&self, at: usize) -> Option<Rect> {
        let inside = self.inside(at, false);
        let line = self.paragraph.lines.iter().find(|line| line.range.start <= inside && inside < line.content_end)?;
        let cell = line.cells.iter().find(|cell| cell.range.start == inside)?;
        Some(Rect::new(self.indent + cell.x0, line.top, self.indent + cell.x1, line.top + line.height))
    }

    /// Where the input method works: the clause or the caret in the composed text. `None`: nothing is composed here.
    pub fn composing(&self) -> Option<Rect> {
        let over = self.overlay.as_ref()?;
        self.caret_at(Between::before(over.cursor.as_ref().map_or(over.preedit.end, |clause| clause.start)))
    }

    /// Where the input method shows its caret: `None` when it shows none, or when nothing is composed here.
    pub fn composing_caret(&self) -> Option<Rect> {
        self.caret_at(Between::before(self.overlay.as_ref()?.cursor.as_ref()?.end))
    }

    pub fn is_composing(&self) -> bool {
        self.overlay.is_some()
    }

    /// The nearest byte, and whether it is at the end of a line that goes on.
    pub fn hit(&self, point: Point) -> (usize, bool) {
        self.hit_letter(point).0
    }

    /// Also says whether the point is on a letter.
    pub(crate) fn hit_letter(&self, point: Point) -> ((usize, bool), bool) {
        let found = self.paragraph.hit(Point::new(point.x - self.indent, point.y));
        found.map_or(((0, false), false), |found| (self.place(found.caret), found.inside))
    }

    /// The inlays, as an index in [`Row::inlays`] and where it stands.
    pub(crate) fn inlay_rects(&self) -> impl Iterator<Item = (usize, Rect)> + '_ {
        let ranges = self.shown.inlays.iter().enumerate().filter(|(_, range)| !range.is_empty());
        ranges.flat_map(|(index, range)| {
            let inside = self.composed(range.start, true)..self.composed(range.end, true);
            self.rects_of(inside).into_iter().map(move |rect| (index, rect))
        })
    }

    /// Where the text of the last line ends.
    pub(crate) fn end_x(&self) -> f32 {
        let line = self.paragraph.lines.last();
        self.indent + line.map_or(0.0, |line| line.cells.iter().map(|cell| cell.x1).fold(line.origin, f32::max))
    }

    /// `lines` down, or up when negative, to the place nearest to `goal_x`, which is where the moving began and comes
    /// back for the next step. `None`: that is beyond the row.
    pub fn vertical(&self, at: usize, ends_line: bool, lines: isize, goal_x: Option<f32>) -> Option<(usize, bool, f32)> {
        let from = self.between(at, ends_line);
        let line = self.paragraph.caret(from)?.line.checked_add_signed(lines)?;
        if line >= self.lines() {
            return None;
        }
        let (place, goal) = self.paragraph.vertical(from, lines, goal_x.map(|x| x - self.indent))?;
        let (at, ends_line) = self.place(place);
        Some((at, ends_line, goal + self.indent))
    }

    /// The start or the end of the line on the screen.
    pub fn line_edge(&self, at: usize, ends_line: bool, end: bool) -> (usize, bool) {
        let edge = self.paragraph.line_edge(self.between(at, ends_line), end);
        edge.map_or((at, ends_line), |place| self.place(place))
    }

    /// Where these bytes are shown, line by line. An empty range is as wide as a caret.
    pub fn rects(&self, range: Range<usize>) -> Vec<Rect> {
        self.rects_of(self.range(&range))
    }

    fn rects_of(&self, range: Range<usize>) -> Vec<Rect> {
        if range.is_empty() {
            return self.caret_at(Between::before(range.start)).into_iter().collect();
        }
        self.paragraph.selection(range).iter().map(|rect| rect.translate(self.indent, 0.0)).collect()
    }

    /// Marks, selected text, text and composed text. A selection that goes on behind the row ends after its last byte.
    pub fn draw(&self, design: &Design, origin: Point, selections: &[Range<usize>], list: &mut DisplayList) {
        let moved = |rect: Rect| rect.translate(origin.x, origin.y);
        for mark in &self.row.marks {
            let (fill, border) = match mark.look {
                MarkLook::Fill(color) => (color, None),
                MarkLook::Frame(color) => (Rgba8::TRANSPARENT, Some(Border { width: 1.0, color })),
                _ => continue,
            };
            for rect in self.mark_rects(&mark.range).into_iter().map(moved) {
                list.push(Prim::RRect { rect, radius: 2.0, fill, border });
            }
        }
        let length = self.row.text.len();
        let chosen = selections.iter().filter(|range| !range.is_empty() && range.start <= length);
        let chosen: Vec<_> = chosen.map(|range| (self.range(&(range.start..range.end.min(length))), range.end > length)).collect();
        let color = design.color(ColorToken::AccentRowTint);
        for (range, and_break) in &chosen {
            if !range.is_empty() {
                for rect in self.rects_of(range.clone()).into_iter().map(moved) {
                    list.push(Prim::Rect { rect, color });
                }
            }
            if let Some(line) = self.paragraph.lines.last().filter(|_| *and_break && self.row.breaks) {
                let end = if line.rtl { line.cells.first().map(|cell| cell.x0 - BREAK) } else { line.cells.last().map(|cell| cell.x1) };
                let rect = Rect::xywh(self.indent + end.unwrap_or(line.origin), line.top, BREAK, line.height);
                list.push(Prim::Rect { rect: moved(rect), color });
            }
        }
        let colors = self.row.colors.iter().map(|(range, color)| (self.range(range), *color));
        let mut colors: Vec<_> = colors.filter(|(range, _)| !range.is_empty()).collect();
        for (inlay, range) in self.row.inlays.iter().zip(&self.shown.inlays).filter(|(_, range)| !range.is_empty()) {
            recolor(&mut colors, self.composed(range.start, true)..self.composed(range.end, true), inlay.color);
        }
        for (index, rect) in self.inlay_rects() {
            let (rect, inlay) = (moved(rect), &self.row.inlays[index]);
            if let Some(fill) = inlay.swatch {
                let size = (rect.h() * 0.5).round();
                let rect = Rect::xywh(rect.x0 + 1.0, rect.y0 + (rect.h() - size) / 2.0, size, size);
                let border = Some(Border { width: 1.0, color: design.color(ColorToken::EdgeControl) });
                list.push(Prim::RRect { rect, radius: 1.0, fill, border });
            } else {
                let rect = rect.inset(0.0, 2.0, 0.0, 2.0);
                list.push(Prim::RRect { rect, radius: 3.0, fill: design.color(ColorToken::SurfaceRaised), border: None });
            }
        }
        let at = Point::new(origin.x + self.indent, origin.y);
        self.paragraph.draw(list, at, 0..self.lines(), design.color(ColorToken::TextPrimary), &colors);
        self.draw_blanks(design, at, &chosen, list);
        for mark in &self.row.marks {
            let rects = self.mark_rects(&mark.range).into_iter().map(moved);
            match mark.look {
                MarkLook::Under(color) => rects.for_each(|rect| line_under(rect, 1.0, color, list)),
                MarkLook::Wave(color) => rects.for_each(|rect| wave(rect, color, list)),
                MarkLook::Strike(color) => rects.for_each(|rect| {
                    let rect = Rect::xywh(rect.x0, (rect.y0 + rect.y1) / 2.0, rect.w(), 1.0);
                    list.push(Prim::Rect { rect, color });
                }),
                MarkLook::Fill(_) | MarkLook::Frame(_) => {}
            }
        }
        let Some(over) = &self.overlay else { return };
        let color = design.color(ColorToken::TextPrimary);
        let clause = over.cursor.clone().filter(|clause| !clause.is_empty());
        for (range, thick) in [(Some(over.preedit.clone()), 1.0), (clause, 2.0)] {
            let rects = range.map(|range| self.rects_of(range)).unwrap_or_default();
            rects.into_iter().map(moved).for_each(|rect| line_under(rect, thick, color, list));
        }
    }

    /// A mark without text, as at the end of a line, is as wide as a letter.
    fn mark_rects(&self, range: &Range<usize>) -> Vec<Rect> {
        let inside = self.range(range);
        let empty = inside.is_empty();
        let mut rects = self.rects_of(inside);
        if let Some(rect) = rects.first_mut().filter(|_| empty) {
            rect.x1 = rect.x0 + rect.h() * 0.4;
        }
        rects
    }

    fn draw_blanks(&self, design: &Design, at: Point, chosen: &[(Range<usize>, bool)], list: &mut DisplayList) {
        let show = self.blanks;
        if show == Blanks::None || show == Blanks::Selection && chosen.is_empty() {
            return;
        }
        let text = self.text();
        let written = text.trim_end_matches([' ', '\t']).len();
        let begins = text.len() - text.trim_start_matches([' ', '\t']).len();
        let blank = |at: usize| text.as_bytes().get(at).is_none_or(|byte| matches!(byte, b' ' | b'\t'));
        let color = design.color(ColorToken::TextDisabled);
        let cells = self.paragraph.lines.iter().flat_map(|line| line.cells.iter().map(move |cell| (line, cell)));
        for (line, cell) in cells {
            let byte = cell.range.start;
            let tab = match text.as_bytes().get(byte) {
                Some(b' ') => false,
                Some(b'\t') => true,
                _ => continue,
            };
            let shown = match show {
                Blanks::None => false,
                Blanks::All => true,
                Blanks::Trailing => byte >= written,
                Blanks::Selection => chosen.iter().any(|(range, _)| range.contains(&byte)),
                Blanks::Boundary => tab || byte < begins || byte >= written || blank(byte - 1) || blank(byte + 1),
            };
            if !shown {
                continue;
            }
            let middle = at.y + line.top + line.height / 2.0;
            if !tab {
                let rect = Rect::xywh(at.x + (cell.x0 + cell.x1) / 2.0 - 1.0, middle - 1.0, 2.0, 2.0);
                list.push(Prim::Rect { rect, color });
                continue;
            }
            let (a, b) = (Point::new(at.x + cell.x0 + 2.0, middle), Point::new(at.x + cell.x1 - 2.0, middle));
            if b.x > a.x {
                list.push(Prim::Line { a, b, width: 1.0, color });
                let (tip, back) = if cell.rtl { (a, 3.0) } else { (b, -3.0) };
                for down in [-3.0, 3.0] {
                    list.push(Prim::Line { a: Point::new(tip.x + back, middle + down), b: tip, width: 1.0, color });
                }
            }
        }
    }
}

fn line_under(rect: Rect, thick: f32, color: Rgba8, list: &mut DisplayList) {
    let rect = Rect::xywh(rect.x0, rect.y1 - 1.0 - thick, rect.w(), thick);
    list.push(Prim::Rect { rect, color });
}

fn wave(rect: Rect, color: Rgba8, list: &mut DisplayList) {
    const STEP: f32 = 2.5;
    let y = |up: bool| rect.y1 - if up { 3.5 } else { 1.0 };
    let (mut x, mut up) = (rect.x0, false);
    while x < rect.x1 {
        let next = (x + STEP).min(rect.x1);
        list.push(Prim::Line { a: Point::new(x, y(up)), b: Point::new(next, y(!up)), width: 1.0, color });
        (x, up) = (next, !up);
    }
}
