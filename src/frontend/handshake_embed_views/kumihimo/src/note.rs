//! The lines of an embedded note as one drawing.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use handshake_embed_views_model::{Line, Look, Mark};
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::{DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle, Span};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken};

use crate::nodes::{style, Laid};

/// How far each level of a list or quote stands to the right.
const STEP: f32 = 22.0;
/// The least that is left for the text, however deep it stands.
const NARROWEST: f32 = 80.0;
const BOLD: u16 = 700;
/// How much larger a heading is than the text, by level.
const HEADINGS: [f32; 6] = [1.8, 1.5, 1.3, 1.15, 1.05, 1.0];

pub fn lay_lines(text: &mut Text, design: &Design, lines: &[Line], width: f32) -> Laid {
    let mut list = DisplayList::default();
    let gap = design.metric(M::SpacingS3);
    let mut y = 0.0;
    for line in lines {
        let quotes = f32::from(line.quote) * STEP;
        let left = (quotes + f32::from(line.depth) * STEP).min((width - NARROWEST).max(0.0));
        let height = one(text, design, line, left, y, width, &mut list);
        for quote in 0..line.quote {
            let x = f32::from(quote) * STEP + 4.0;
            if x < left {
                list.push(Prim::Rect { rect: Rect::xywh(x, y, 2.0, height + gap), color: design.color(ColorToken::EdgeControl) });
            }
        }
        y += height + gap;
    }
    Laid { list: Arc::new(list), width, height: (y - gap).max(0.0) }
}

fn one(text: &mut Text, design: &Design, line: &Line, left: f32, top: f32, width: f32, list: &mut DisplayList) -> f32 {
    let token = if line.look == Look::Code { TextToken::Mono } else { TextToken::Body };
    let (mut run, mut height) = style(text, token);
    match line.look {
        Look::Rule => {
            let rect = Rect::xywh(left, top + (height / 2.0).round(), width - left, 1.0);
            list.push(Prim::Rect { rect, color: design.color(ColorToken::EdgeControl) });
            return height;
        }
        Look::Heading(level) => {
            let larger = HEADINGS[usize::from(level.clamp(1, 6)) - 1];
            run = RunStyle { size: run.size * larger, weight: BOLD, ..run };
            height *= larger;
        }
        Look::Text | Look::Code => {}
    }
    let primary = design.color(ColorToken::TextPrimary);
    if let Some(sign) = &line.sign {
        if let Ok(sign) = text.paragraph(&ParagraphRequest::new(sign, run, height)) {
            let x = (left - sign.width - 6.0).max(0.0);
            sign.draw(list, Point::new(x, top), 0..sign.lines.len(), design.color(ColorToken::TextSecondary), &[]);
        }
    }
    let pad = if line.look == Look::Code { design.metric(M::SpacingS4) } else { 0.0 };
    let (spans, colors) = dressed(text, design, line, run);
    let request = ParagraphRequest {
        spans: &spans,
        wrap_width: Some((width - left - 2.0 * pad).max(1.0)),
        ..ParagraphRequest::new(&line.text, run, height)
    };
    // A refusal is kept in the diagnostics of `Text`.
    let Ok(paragraph) = text.paragraph(&request) else { return height };
    let origin = Point::new(left + pad, top + pad);
    if pad > 0.0 {
        let rect = Rect::xywh(left, top, width - left, paragraph.height + 2.0 * pad);
        let radius = design.metric(M::RadiusR1Control);
        list.push(Prim::RRect { rect, radius, fill: design.color(ColorToken::SurfaceField), border: None });
    }
    let marked = |mark: Mark| line.marks.iter().filter(move |(_, found)| *found == mark).map(|(range, _)| range.clone());
    for rect in marked(Mark::Code).flat_map(|range| paragraph.selection(range)) {
        list.push(Prim::Rect { rect: rect.translate(origin.x, origin.y), color: design.color(ColorToken::SurfaceField) });
    }
    paragraph.draw(list, origin, 0..paragraph.lines.len(), primary, &colors);
    for rect in marked(Mark::Strike).flat_map(|range| paragraph.selection(range)) {
        let rect = rect.translate(origin.x, origin.y);
        let middle = ((rect.y0 + rect.y1) / 2.0).round();
        list.push(Prim::Rect { rect: Rect::new(rect.x0, middle, rect.x1, middle + 1.0), color: primary });
    }
    paragraph.height + 2.0 * pad
}

/// The fonts and colours of the marks. Kumihimo has no slanted letters: italic has a colour of its own instead.
fn dressed(text: &Text, design: &Design, line: &Line, base: RunStyle) -> (Vec<Span>, Vec<(Range<usize>, Rgba8)>) {
    let mono = style(text, TextToken::Mono).0;
    let edges: BTreeSet<usize> = line.marks.iter().flat_map(|(range, _)| [range.start, range.end]).collect();
    let edges: Vec<usize> = edges.into_iter().collect();
    let (mut spans, mut colors) = (Vec::new(), Vec::new());
    for edge in edges.windows(2) {
        let range = edge[0]..edge[1];
        let has = |mark: Mark| {
            line.marks.iter().any(|(at, found)| *found == mark && at.start <= range.start && range.end <= at.end)
        };
        let mut run = base;
        if has(Mark::Bold) {
            run.weight = BOLD;
        }
        if has(Mark::Code) {
            run.mono = mono.mono;
            run.size = base.size * 0.94;
        }
        if run != base {
            spans.push(Span { range: range.clone(), style: run });
        }
        if has(Mark::Link) {
            colors.push((range, design.color(ColorToken::AccentText)));
        } else if has(Mark::Italic) {
            colors.push((range, design.color(ColorToken::TextSecondary)));
        }
    }
    (spans, colors)
}
