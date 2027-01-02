//! What the assist shows in and around the lines: words above and behind them, signs, text between letters.

use handshake_text_drawing::{Inlay, Row, Sign};
use handshake_text_view_session::{Extra, Extras, SignLook};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::ColorToken;

use crate::colors;
use crate::pane::TextPane;

/// Between words above a line, and between a line and the text behind it, in letters.
const APART: f32 = 3.0;

/// The extras of the lines in sight, as they were drawn last.
#[derive(Default)]
pub(crate) struct Around {
    extras: Extras,
    pressable: Vec<(Rect, Extra)>,
}

impl Around {
    /// Gives the rows their part of it.
    pub fn give(&mut self, extras: Extras, rows: &mut [Row], design: &Design) {
        self.extras = extras;
        for (id, one) in self.extras.between.iter().enumerate() {
            let row = rows.partition_point(|row| row.start <= one.at).checked_sub(1).map(|row| &mut rows[row]);
            let Some(row) = row.filter(|row| one.at <= row.start + row.text.len()) else { continue };
            let swatch = one.swatch.map(|[r, g, b, a]| Rgba8 { r, g, b, a });
            let color = design.color(ColorToken::TextSecondary);
            row.inlays.push(Inlay { at: one.at - row.start, shown: one.text.clone(), color, swatch, id });
        }
        for row in rows {
            row.inlays.sort_by_key(|inlay| inlay.at);
            let own = self.extras.signs.iter().filter(|sign| sign.line == row.line);
            row.signs.extend(own.map(|sign| look_of(sign.look, colors::of_tone(design, sign.tone))));
        }
    }

    pub fn at(&self, at: Point) -> Option<Extra> {
        self.pressable.iter().find(|(rect, _)| rect.contains(at)).map(|(_, which)| *which)
    }
}

fn look_of(look: SignLook, color: Rgba8) -> Sign {
    match look {
        SignLook::Bulb => Sign::Bulb(color),
        SignLook::Dot => Sign::Dot(color),
        SignLook::Bar => Sign::Bar(color),
    }
}

impl TextPane {
    /// The words above and behind the lines, after the rows were drawn.
    pub(crate) fn draw_around(&mut self, words: Rect, (design, text, list): (&Design, &mut Text, &mut DisplayList)) {
        self.around.pressable.clear();
        let style = self.style();
        let apart = APART * style.size * 0.6;
        list.push(Prim::PushScissor(words));
        for (index, sign) in self.around.extras.signs.iter().enumerate() {
            let rect = self.surface.sign(sign.line, look_of(sign.look, Rgba8::TRANSPARENT));
            self.around.pressable.extend(rect.map(|rect| (rect, Extra::Sign(index))));
        }
        list.push(Prim::PushScissor(self.surface.words().intersect(&words)));
        let mut line_ends: Vec<(usize, f32)> = Vec::new();
        for (index, one) in self.around.extras.behind.iter().enumerate() {
            let Some(place) = self.surface.behind(one.line) else { continue };
            // Several stand behind each other.
            let before = line_ends.iter().rfind(|(line, _)| *line == one.line).map_or(place.x0, |(_, end)| *end);
            let shown = one.text.lines().next().unwrap_or_default();
            let request = ParagraphRequest::new(shown, style, place.h());
            let Ok(paragraph) = text.paragraph(&request) else { continue };
            let at = Point::new(before + apart, place.y0);
            paragraph.draw(list, at, 0..1, colors::of_tone(design, one.tone), &[]);
            line_ends.push((one.line, at.x + paragraph.width));
            self.around.pressable.push((Rect::xywh(at.x, at.y, paragraph.width, place.h()), Extra::Behind(index)));
        }
        let small = RunStyle { size: style.size * 0.85, mono: false, ..style };
        let mut line_ends: Vec<(usize, f32)> = Vec::new();
        for (index, one) in self.around.extras.above.iter().enumerate() {
            let Some(line) = self.surface.indent(one.line) else { continue };
            let height = self.line_height();
            let mut x = line_ends.iter().rfind(|(line, _)| *line == one.line).map_or(line.x0, |(_, end)| *end);
            for (word, shown) in one.words.iter().enumerate() {
                let Ok(paragraph) = text.paragraph(&ParagraphRequest::new(shown, small, height)) else { continue };
                let rect = Rect::xywh(x, line.y0 - height, paragraph.width, height);
                let under = self.pointer.is_some_and(|at| rect.contains(at));
                let color = if under { ColorToken::AccentBase } else { ColorToken::TextTertiary };
                paragraph.draw(list, Point::new(x, rect.y0), 0..1, design.color(color), &[]);
                self.around.pressable.push((rect, Extra::Above(index, word)));
                x = rect.x1 + apart;
            }
            line_ends.push((one.line, x));
        }
        list.push(Prim::PopScissor);
        list.push(Prim::PopScissor);
    }
}
