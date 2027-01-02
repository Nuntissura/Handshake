//! Draws the lines that are laid out: grounds and bars first, then the text, then what stands beside it.

use std::ops::Range;

use kumihimo_ui::design::Design;
use kumihimo_ui::display::{Border, DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::tokens::ColorToken;

use crate::line::{of_highlight, rgb, Line, FRAME, ICON, LEVEL};

impl Line {
    /// `at`: the top left of the line on the screen. `selections` are bytes of the note.
    pub(crate) fn draw(&self, design: &Design, at: Point, column: f32, selections: &[Range<usize>], list: &mut DisplayList) {
        let height = self.height();
        let faint = design.color(ColorToken::TextTertiary);
        for (depth, frame) in self.row.frames.iter().enumerate() {
            let (left, right) = (depth as f32 * FRAME, if depth == 0 { 0.0 } else { FRAME / 2.0 });
            let rect = Rect::new(at.x + left, at.y, at.x + column - right, at.y + height);
            let bar = Rect::xywh(rect.x0, rect.y0, 3.0, height);
            match frame.colour {
                Some(colour) => {
                    list.push(Prim::Rect { rect, color: rgb(colour, 26) });
                    list.push(Prim::Rect { rect: bar, color: rgb(colour, 255) });
                }
                None => list.push(Prim::Rect { rect: bar, color: design.color(ColorToken::EdgeControl) }),
            }
        }
        let frames = self.row.frames.len() as f32 * FRAME;
        let right = column - if self.row.frames.is_empty() { 0.0 } else { FRAME };
        if self.row.code.is_some() {
            let from = frames + self.row.depth as f32 * LEVEL;
            let rect = Rect::new(at.x + from, at.y + self.above, at.x + right, at.y + self.above + self.inner());
            list.push(Prim::Rect { rect, color: design.color(ColorToken::SurfaceField) });
        }
        let origin = Point::new(at.x + self.x, at.y + self.above);
        if self.row.rule {
            let y = at.y + self.above + self.inner() / 2.0;
            let rect = Rect::new(at.x + frames, y, at.x + right, y + 1.0);
            list.push(Prim::Rect { rect, color: design.color(ColorToken::EdgeControl) });
        }
        let start = self.row.range.start;
        let own = selections.iter().filter(|range| range.start <= self.row.range.end && range.end > start);
        let own: Vec<_> = own.map(|range| range.start.max(start) - start..range.end - start).collect();
        if !self.bare {
            self.laid.draw(design, origin, &own, list);
        }
        if let Some(marker) = &self.marker {
            let room = if self.row.check.is_some() { 22.0 } else { 0.0 };
            marker.draw(design, Point::new(origin.x - room - marker.width() - 8.0, origin.y), &[], list);
        }
        if let Some(icon) = &self.icon {
            icon.draw(design, Point::new(origin.x - ICON + (ICON - 8.0 - icon.width()) / 2.0, origin.y), &[], list);
        }
        if let Some(language) = &self.language {
            language.draw(design, Point::new(at.x + right - language.width() - 8.0, origin.y), &[], list);
        }
        for ((_, dot), swatch) in self.swatches().into_iter().zip(&self.row.swatches) {
            let dot = dot.translate(at.x, at.y);
            let fill = rgb(of_highlight(swatch.colour), 255);
            list.push(Prim::RRect { rect: dot, radius: dot.w() / 2.0, fill, border: Some(Border { width: 1.0, color: faint }) });
        }
        if let (Some(rect), Some(check)) = (self.check(), &self.row.check) {
            draw_check(design, rect.translate(at.x, at.y), check.status, list);
        }
        if let (Some(rect), Some(open)) = (self.arrow(), self.row.open) {
            let rect = rect.translate(at.x, at.y);
            let middle = Point::new((rect.x0 + rect.x1) / 2.0, (rect.y0 + rect.y1) / 2.0);
            let points = if open { [(-4.0, -2.0), (0.0, 2.0), (4.0, -2.0)] } else { [(-2.0, -4.0), (2.0, 0.0), (-2.0, 4.0)] };
            lines(middle, &points, 1.5, faint, list);
        }
    }
}

/// An open box, a ticked one, or one with the sign of another state.
fn draw_check(design: &Design, rect: Rect, status: char, list: &mut DisplayList) {
    let open = status == ' ';
    let fill = if open { Rgba8::TRANSPARENT } else { design.color(ColorToken::AccentBase) };
    let border = Some(Border { width: 1.0, color: design.color(if open { ColorToken::TextTertiary } else { ColorToken::AccentBase }) });
    list.push(Prim::RRect { rect, radius: 3.0, fill, border });
    let middle = Point::new((rect.x0 + rect.x1) / 2.0, (rect.y0 + rect.y1) / 2.0);
    let color = design.color(ColorToken::TextOnAccent);
    match status {
        ' ' => {}
        'x' | 'X' => lines(middle, &[(-4.0, 0.0), (-1.0, 3.0), (4.0, -3.0)], 2.0, color, list),
        // Any other character is a state of the person: neither open nor done.
        _ => lines(middle, &[(-4.0, 0.0), (4.0, 0.0)], 2.0, color, list),
    }
}

fn lines(middle: Point, points: &[(f32, f32)], width: f32, color: Rgba8, list: &mut DisplayList) {
    let at = |(x, y): (f32, f32)| Point::new(middle.x + x, middle.y + y);
    for pair in points.windows(2) {
        list.push(Prim::Line { a: at(pair[0]), b: at(pair[1]), width, color });
    }
}
