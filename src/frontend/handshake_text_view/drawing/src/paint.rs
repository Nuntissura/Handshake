//! Draws the rows that are laid out.

use kumihimo_ui::design::Design;
use kumihimo_ui::display::{DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::ParagraphRequest;
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::ColorToken;

use crate::row::Sign;
use crate::surface::{CaretShape, Numbers, Placed, Shot, Surface, GAP, LANE};

const BAR: f32 = 2.0;

impl Surface {
    /// Draws what was laid out. `carets`: how they look, `None` while they are not shown (without the keyboard, or
    /// between two blinks).
    pub fn draw(&self, design: &Design, text: &mut Text, shot: &Shot<'_>, carets: Option<CaretShape>, list: &mut DisplayList) {
        list.push(Prim::PushScissor(self.area));
        let current = self.current_lines(shot);
        let ground = design.color(ColorToken::SurfaceRowHover);
        for placed in self.placed.iter().filter(|placed| shot.look.current_line && current.contains(&placed.row().line)) {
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
        bare.filter_map(|caret| self.row_of(*caret)).map(|at| self.placed[at].row().line).collect()
    }

    fn draw_margin(&self, design: &Design, text: &mut Text, shot: &Shot<'_>, list: &mut DisplayList) {
        let look = shot.look;
        let lines: Vec<usize> = shot.carets.iter().filter_map(|caret| self.row_of(*caret)).map(|at| self.placed[at].row().line).collect();
        let text_edge = self.area.x0 + self.margin - GAP;
        let numbers_end = text_edge - if look.folds { LANE } else { GAP / 2.0 };
        for placed in &self.placed {
            for sign in &placed.row().signs {
                match sign {
                    Sign::Bar(color) => {
                        let rect = Rect::xywh(text_edge, placed.top, 3.0, placed.height);
                        list.push(Prim::Rect { rect, color: *color });
                    }
                    Sign::Dot(color) if placed.row().first => {
                        let size = (look.line_height * 0.55).min(LANE - 4.0);
                        let rect = Rect::xywh(self.area.x0 + 2.0, placed.top + (placed.height - size) / 2.0, size, size);
                        list.push(Prim::RRect { rect, radius: size / 2.0, fill: *color, border: None });
                    }
                    Sign::Dot(_) => {}
                }
            }
            if !placed.row().first {
                continue;
            }
            if let Some(folded) = placed.row().fold.filter(|_| look.folds) {
                let middle = Point::new(text_edge - LANE / 2.0, placed.top + placed.height / 2.0);
                arrow(middle, folded, design.color(ColorToken::TextSecondary), list);
            }
            let line = placed.row().line;
            let number = match (look.numbers, lines.last()) {
                (Numbers::Off, _) => continue,
                (Numbers::Relative, Some(caret)) if *caret != line => caret.abs_diff(line),
                _ => line + 1,
            };
            let words = number.to_string();
            let Ok(paragraph) = text.paragraph(&ParagraphRequest::new(&words, look.style, look.line_height)) else { continue };
            let color = if lines.contains(&line) { ColorToken::TextPrimary } else { ColorToken::TextTertiary };
            // On the line of the text, also where that is larger.
            let own = paragraph.lines.first().map_or(0.0, |line| line.baseline);
            let down = (placed.laid.baseline() - own).max(0.0);
            let origin = Point::new(numbers_end - paragraph.width, placed.top + down);
            paragraph.draw(list, origin, 0..1, design.color(color), &[]);
        }
    }

    fn draw_row(&self, design: &Design, shot: &Shot<'_>, placed: &Placed, list: &mut DisplayList) {
        let (x, top, row) = (placed.x - self.scroll_x, placed.top, placed.row());
        for level in 0..row.guides {
            let at = x + (level * shot.look.tab) as f32 * self.glyph;
            let token = if row.guide == Some(level) { ColorToken::TextTertiary } else { ColorToken::EdgeSubtle };
            list.push(Prim::Rect { rect: Rect::xywh(at, top, 1.0, placed.height), color: design.color(token) });
        }
        let first = shot.selections.partition_point(|range| range.end < row.start);
        let selected = shot.selections[first..].iter().take_while(|range| range.start <= placed.end());
        let own = selected.map(|range| range.start.max(row.start) - row.start..range.end - row.start);
        placed.laid.draw(design, Point::new(x, top), &own.collect::<Vec<_>>(), list);
    }

    fn draw_carets(&self, design: &Design, shot: &Shot<'_>, shape: CaretShape, list: &mut DisplayList) {
        let color = design.color(ColorToken::TextPrimary);
        for (index, caret) in shot.carets.iter().enumerate() {
            // The input method says where it types, or that no caret is shown.
            if let Some(placed) = self.composing().filter(|_| index + 1 == shot.carets.len()) {
                if let Some(place) = placed.laid.composing_caret() {
                    let place = self.in_part(placed, place);
                    list.push(Prim::Rect { rect: Rect::xywh(place.x0 - BAR / 2.0, place.y0, BAR, place.h()), color });
                }
                continue;
            }
            let Some(place) = self.caret(*caret) else { continue };
            let placed = self.row_of(*caret).map(|at| &self.placed[at]);
            let letter = placed.and_then(|placed| Some(self.in_part(placed, placed.laid.letter(caret.at - placed.row().start)?)));
            let letter = letter.unwrap_or(Rect { x1: place.x0 + self.glyph, ..place });
            let (rect, color) = match shape {
                CaretShape::Bar => (Rect::xywh(place.x0 - BAR / 2.0, place.y0, BAR, place.h()), color),
                CaretShape::Block => (letter, Rgba8 { a: 110, ..color }),
                CaretShape::Under => (Rect { y0: letter.y1 - 2.0, ..letter }, color),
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
