//! Draws the rows that are laid out.

use std::ops::Range;

use kumihimo_ui::design::Design;
use kumihimo_ui::display::{Border, DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::{Caret as Between, Paragraph, ParagraphRequest};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::ColorToken;

use crate::row::{MarkLook, Sign};
use crate::surface::{Blanks, Caret, CaretShape, Numbers, Placed, Shot, Surface, GAP, LANE};

/// The width of a selected line break.
const BREAK: f32 = 6.0;
const BAR: f32 = 2.0;

impl Surface {
    /// Draws what was laid out. `carets`: how they look, `None` while they are not shown (without the keyboard, or
    /// between two blinks).
    pub fn draw(&self, design: &Design, text: &mut Text, shot: &Shot<'_>, carets: Option<CaretShape>, list: &mut DisplayList) {
        list.push(Prim::PushScissor(self.area));
        let current = self.current_lines(shot);
        let ground = design.color(ColorToken::SurfaceRowHover);
        for placed in self.placed.iter().filter(|placed| shot.look.current_line && current.contains(&placed.row.line)) {
            let rect = Rect::xywh(self.area.x0, placed.top, self.area.w(), placed.height);
            list.push(Prim::Rect { rect, color: ground });
        }
        self.draw_margin(design, text, shot, list);
        let words = Rect::new(self.area.x0 + self.margin - GAP / 2.0, self.area.y0, self.area.x1, self.area.y1);
        list.push(Prim::PushScissor(words));
        for column in &shot.look.rulers {
            let x = self.area.x0 + self.margin + *column as f32 * self.glyph - self.scroll_x;
            let rect = Rect::xywh(x, self.area.y0, 1.0, self.area.h());
            list.push(Prim::Rect { rect, color: design.color(ColorToken::EdgeSubtle) });
        }
        for placed in &self.placed {
            self.draw_row(design, shot, placed, list);
        }
        if let Some((at, preedit, clause)) = self.composing() {
            let color = design.color(ColorToken::TextPrimary);
            self.line_under(&self.placed[at], preedit, 1.0, color, list);
            if let Some(clause) = clause.filter(|clause| !clause.is_empty()) {
                self.line_under(&self.placed[at], clause, 2.0, color, list);
            }
        }
        if let Some(shape) = carets {
            self.draw_carets(design, shot, shape, list);
        }
        list.push(Prim::PopScissor);
        list.push(Prim::PopScissor);
    }

    /// The lines with a caret and without selected text.
    fn current_lines(&self, shot: &Shot<'_>) -> Vec<usize> {
        let selected = |at: usize| shot.selections.iter().any(|range| !range.is_empty() && range.start <= at && at <= range.end);
        let bare = shot.carets.iter().filter(|caret| !selected(caret.at));
        bare.filter_map(|caret| self.row_of(*caret)).map(|at| self.placed[at].row.line).collect()
    }

    fn draw_margin(&self, design: &Design, text: &mut Text, shot: &Shot<'_>, list: &mut DisplayList) {
        let look = shot.look;
        let lines: Vec<usize> = shot.carets.iter().filter_map(|caret| self.row_of(*caret)).map(|at| self.placed[at].row.line).collect();
        let text_edge = self.area.x0 + self.margin - GAP;
        let numbers_end = text_edge - if look.folds { LANE } else { GAP / 2.0 };
        for placed in &self.placed {
            for sign in &placed.row.signs {
                match sign {
                    Sign::Bar(color) => {
                        let rect = Rect::xywh(text_edge, placed.top, 3.0, placed.height);
                        list.push(Prim::Rect { rect, color: *color });
                    }
                    Sign::Dot(color) if placed.row.first => {
                        let size = (look.line_height * 0.55).min(LANE - 4.0);
                        let rect = Rect::xywh(self.area.x0 + 2.0, placed.top + (placed.height - size) / 2.0, size, size);
                        list.push(Prim::RRect { rect, radius: size / 2.0, fill: *color, border: None });
                    }
                    Sign::Dot(_) => {}
                }
            }
            if !placed.row.first {
                continue;
            }
            if let Some(folded) = placed.row.fold.filter(|_| look.folds) {
                let middle = Point::new(text_edge - LANE / 2.0, placed.top + placed.height / 2.0);
                arrow(middle, folded, design.color(ColorToken::TextSecondary), list);
            }
            let line = placed.row.line;
            let number = match (look.numbers, lines.last()) {
                (Numbers::Off, _) => continue,
                (Numbers::Relative, Some(caret)) if *caret != line => caret.abs_diff(line),
                _ => line + 1,
            };
            let words = number.to_string();
            let Ok(paragraph) = text.paragraph(&ParagraphRequest::new(&words, look.style, look.line_height)) else { continue };
            let color = if lines.contains(&line) { ColorToken::TextPrimary } else { ColorToken::TextTertiary };
            // On the line of the text, also where that is larger.
            let base = |of: &Paragraph| of.lines.first().map_or(0.0, |line| line.baseline);
            let down = (base(&placed.paragraph) - base(&paragraph)).max(0.0);
            let origin = Point::new(numbers_end - paragraph.width, placed.top + down);
            paragraph.draw(list, origin, 0..1, design.color(color), &[]);
        }
    }

    fn draw_row(&self, design: &Design, shot: &Shot<'_>, placed: &Placed, list: &mut DisplayList) {
        let (x, top) = (placed.x - self.scroll_x, placed.top);
        let row = &placed.row;
        for level in 0..row.guides {
            let at = x + (level * shot.look.tab) as f32 * self.glyph;
            let token = if row.guide == Some(level) { ColorToken::TextTertiary } else { ColorToken::EdgeSubtle };
            list.push(Prim::Rect { rect: Rect::xywh(at, top, 1.0, placed.height), color: design.color(token) });
        }
        for mark in &row.marks {
            let (fill, border) = match mark.look {
                MarkLook::Fill(color) => (color, None),
                MarkLook::Frame(color) => (Rgba8::TRANSPARENT, Some(Border { width: 1.0, color })),
                _ => continue,
            };
            for rect in self.rects(placed, &placed.range(&mark.range)) {
                list.push(Prim::RRect { rect, radius: 2.0, fill, border });
            }
        }
        let first = shot.selections.partition_point(|range| range.end < row.start);
        let selected = shot.selections[first..].iter().take_while(|range| range.start <= placed.end());
        let selected: Vec<_> = selected.filter(|range| !range.is_empty()).collect();
        let color = design.color(ColorToken::AccentRowTint);
        for range in &selected {
            if let Some(own) = placed.own(range).filter(|own| !own.is_empty()) {
                for rect in self.rects(placed, &placed.range(&own)) {
                    list.push(Prim::Rect { rect, color });
                }
            }
            if row.breaks && range.end > placed.end() {
                let line = placed.paragraph.lines.first();
                let end = line.and_then(|line| line.cells.last().map(|cell| cell.x1).or(Some(line.origin)));
                let rect = Rect::xywh(x + end.unwrap_or(0.0), top, BREAK, placed.height);
                list.push(Prim::Rect { rect, color });
            }
        }
        let colors = row.colors.iter().map(|(range, color)| (placed.range(range), *color));
        let colors: Vec<_> = colors.filter(|(range, _)| !range.is_empty()).collect();
        let lines = 0..placed.paragraph.lines.len();
        placed.paragraph.draw(list, Point::new(x, top), lines, design.color(ColorToken::TextPrimary), &colors);
        self.draw_blanks(design, shot.look.blanks, placed, &selected, list);
        for mark in &row.marks {
            let range = placed.range(&mark.range);
            match mark.look {
                MarkLook::Under(color) => self.line_under(placed, &range, 1.0, color, list),
                MarkLook::Wave(color) => self.rects(placed, &range).iter().for_each(|rect| wave(rect, color, list)),
                MarkLook::Strike(color) => {
                    for rect in self.rects(placed, &range) {
                        let rect = Rect::xywh(rect.x0, (rect.y0 + rect.y1) / 2.0, rect.w(), 1.0);
                        list.push(Prim::Rect { rect, color });
                    }
                }
                MarkLook::Fill(_) | MarkLook::Frame(_) => {}
            }
        }
    }

    /// Where a range of a paragraph stands in the part. An empty range gets the width of a character.
    fn rects(&self, placed: &Placed, range: &Range<usize>) -> Vec<Rect> {
        let x = placed.x - self.scroll_x;
        let over = |x0: f32, x1: f32| Rect::new(x0 + x, placed.top, x1 + x, placed.top + placed.height);
        if range.is_empty() {
            let at = placed.paragraph.caret(Between::before(range.start));
            return at.map(|at| over(at.x, at.x + self.glyph)).into_iter().collect();
        }
        placed.paragraph.selection(range.clone()).iter().map(|rect| over(rect.x0, rect.x1)).collect()
    }

    fn line_under(&self, placed: &Placed, range: &Range<usize>, thick: f32, color: Rgba8, list: &mut DisplayList) {
        for rect in self.rects(placed, range) {
            let rect = Rect::xywh(rect.x0, rect.y1 - 1.0 - thick, rect.w(), thick);
            list.push(Prim::Rect { rect, color });
        }
    }

    fn draw_blanks(&self, design: &Design, show: Blanks, placed: &Placed, selected: &[&Range<usize>], list: &mut DisplayList) {
        if show == Blanks::None || show == Blanks::Selection && selected.is_empty() {
            return;
        }
        let text = placed.words();
        let written = text.trim_end_matches([' ', '\t']).len();
        let begins = text.len() - text.trim_start_matches([' ', '\t']).len();
        let blank = |at: usize| text.as_bytes().get(at).is_none_or(|byte| matches!(byte, b' ' | b'\t'));
        let chosen: Vec<_> = selected.iter().filter_map(|range| placed.own(range)).map(|own| placed.range(&own)).collect();
        let color = design.color(ColorToken::TextDisabled);
        let (x, middle) = (placed.x - self.scroll_x, placed.top + placed.height / 2.0);
        for cell in placed.paragraph.lines.iter().flat_map(|line| &line.cells) {
            let at = cell.range.start;
            let tab = match text.as_bytes().get(at) {
                Some(b' ') => false,
                Some(b'\t') => true,
                _ => continue,
            };
            let shown = match show {
                Blanks::None => false,
                Blanks::All => true,
                Blanks::Trailing => at >= written,
                Blanks::Selection => chosen.iter().any(|range| range.contains(&at)),
                Blanks::Boundary => tab || at < begins || at >= written || blank(at - 1) || blank(at + 1),
            };
            if !shown {
                continue;
            }
            if !tab {
                let rect = Rect::xywh(x + (cell.x0 + cell.x1) / 2.0 - 1.0, middle - 1.0, 2.0, 2.0);
                list.push(Prim::Rect { rect, color });
                continue;
            }
            let (a, b) = (Point::new(x + cell.x0 + 2.0, middle), Point::new(x + cell.x1 - 2.0, middle));
            if b.x > a.x {
                list.push(Prim::Line { a, b, width: 1.0, color });
                let (tip, back) = if cell.rtl { (a, 3.0) } else { (b, -3.0) };
                for down in [-3.0, 3.0] {
                    list.push(Prim::Line { a: Point::new(tip.x + back, middle + down), b: tip, width: 1.0, color });
                }
            }
        }
    }

    fn draw_carets(&self, design: &Design, shot: &Shot<'_>, shape: CaretShape, list: &mut DisplayList) {
        let color = design.color(ColorToken::TextPrimary);
        let composing = self.composing();
        let own_place = |caret: &Caret| {
            let at = self.row_of(*caret)?;
            let placed = &self.placed[at];
            Some((at, placed.inside(caret.at - placed.row.start, false), caret.ends_row))
        };
        for (index, caret) in shot.carets.iter().enumerate() {
            let place = match composing {
                // The input method says where it types, or that no caret is shown.
                Some((at, _, clause)) if index + 1 == shot.carets.len() => clause.map(|clause| (at, clause.end, false)),
                _ => own_place(caret),
            };
            let Some((at, inside, upstream)) = place else { continue };
            let Some(x) = self.x_of(at, inside, upstream) else { continue };
            let placed = &self.placed[at];
            let (top, height) = (placed.top, placed.height);
            let cell = placed.paragraph.lines.iter().flat_map(|line| &line.cells).find(|cell| cell.range.start == inside);
            let left = placed.x - self.scroll_x;
            let (x0, x1) = cell.map_or((x, x + self.glyph), |cell| (left + cell.x0, left + cell.x1));
            let (rect, color) = match shape {
                CaretShape::Bar => (Rect::xywh(x - BAR / 2.0, top, BAR, height), color),
                CaretShape::Block => (Rect::new(x0, top, x1, top + height), Rgba8 { a: 110, ..color }),
                CaretShape::Under => (Rect::new(x0, top + height - 2.0, x1, top + height), color),
            };
            list.push(Prim::Rect { rect, color });
        }
    }
}

fn arrow(middle: Point, folded: bool, color: Rgba8, list: &mut DisplayList) {
    let at = |x: f32, y: f32| Point::new(middle.x + x, middle.y + y);
    let (a, tip, b) = if folded {
        (at(-2.0, -4.0), at(2.0, 0.0), at(-2.0, 4.0))
    } else {
        (at(-4.0, -2.0), at(0.0, 2.0), at(4.0, -2.0))
    };
    list.push(Prim::Line { a, b: tip, width: 1.5, color });
    list.push(Prim::Line { a: tip, b, width: 1.5, color });
}

fn wave(rect: &Rect, color: Rgba8, list: &mut DisplayList) {
    const STEP: f32 = 2.5;
    let y = |up: bool| rect.y1 - if up { 3.5 } else { 1.0 };
    let (mut x, mut up) = (rect.x0, false);
    while x < rect.x1 {
        let next = (x + STEP).min(rect.x1);
        list.push(Prim::Line { a: Point::new(x, y(up)), b: Point::new(next, y(!up)), width: 1.0, color });
        (x, up) = (next, !up);
    }
}
