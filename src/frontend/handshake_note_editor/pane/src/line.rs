//! One line of a note, laid out with its boxes, its marker and its room.

use std::ops::Range;

use handshake_note_presentation::{CodeColours, Embed, Ground, HighlightScope, Look, Page, Place, Row, Tone, View};
use handshake_note_structure::Colour;
use handshake_rich_editor_embed_loading::EmbedSource;
use handshake_text_drawing::{Blanks, Instead, LaidRow, Mark, MarkLook, Row as Given, RowLook};
use kumihimo_ui::composition::CompositionState;
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::RunStyle;
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, Theme};

use crate::embeds::{key, Placed, GAP};

pub(crate) const SIZE: f32 = 16.0;
pub(crate) const LINE: f32 = 24.0;
const CODE_SIZE: f32 = 14.0;
/// The heights of letters in headings 1 to 6.
const HEADINGS: [f32; 6] = [26.0, 23.0, 21.0, 19.0, 17.0, 16.0];
/// What a level of a list moves the text to the right. The marker stands in that room.
pub(crate) const LEVEL: f32 = 26.0;
/// The same for a quote or callout, and the room at its right.
pub(crate) const FRAME: f32 = 16.0;
/// Inside a callout, above its first and under its last line.
pub(crate) const PAD: f32 = 8.0;
/// Before and behind the lines of code.
const CODE_PAD: f32 = 12.0;
/// For the icon of a callout.
pub(crate) const ICON: f32 = 24.0;
const THIN: f32 = 12.0;
/// For the box of a task with a number before it.
const NUMBERED_BOX: f32 = 22.0;

fn placed<'a>(page: &'a Page<'_>) -> impl Fn(&Embed) -> Placed + 'a {
    |embed| {
        let text = page.note.text();
        let key = key(text, &text[embed.range.clone()], embed.range.start);
        let alias = (!embed.text.is_empty() && embed.text != embed.target).then(|| embed.text.clone());
        let source = EmbedSource { key, target: embed.target.clone(), alias_or_size: alias };
        Placed { source, rect: Rect::default() }
    }
}

/// A place in the line: the byte, and whether it is at the end of a line on the screen that goes on.
pub(crate) type Spot = (usize, bool);

pub(crate) struct Line {
    pub row: Row,
    pub laid: LaidRow,
    /// The marker, which ends left of the text.
    pub marker: Option<LaidRow>,
    /// The icon, the language of code, and the sign that a callout is folded, as text.
    pub icon: Option<LaidRow>,
    pub language: Option<LaidRow>,
    /// From the left of the column to the text, and from the top of the line.
    pub x: f32,
    pub above: f32,
    below: f32,
    /// What is embedded, under the text.
    pub embeds: Vec<Placed>,
    /// Only what it embeds is shown, not the text that names it.
    pub bare: bool,
}

pub(crate) fn rgb([r, g, b]: [u8; 3], a: u8) -> Rgba8 {
    Rgba8 { r, g, b, a }
}

/// The colour of a highlight. None: the one without a colour sign.
pub(crate) fn of_highlight(colour: Option<Colour>) -> [u8; 3] {
    match colour {
        None | Some(Colour::Yellow) => [255, 208, 0],
        Some(Colour::Red) => [240, 70, 80],
        Some(Colour::Orange) => [245, 140, 40],
        Some(Colour::Green) => [70, 190, 90],
        Some(Colour::Blue) => [60, 140, 245],
        Some(Colour::Purple) => [160, 100, 240],
    }
}

/// The colours of the code editor (`handshake_text_view/pane/src/colors.rs`).
fn of_scope(design: &Design, scope: HighlightScope) -> Rgba8 {
    let (dark, light) = match scope {
        HighlightScope::Keyword => ([0x56, 0x9c, 0xd6], [0x00, 0x00, 0xff]),
        HighlightScope::String => ([0xce, 0x91, 0x78], [0xa3, 0x15, 0x15]),
        HighlightScope::Comment => ([0x6a, 0x99, 0x55], [0x00, 0x80, 0x00]),
        HighlightScope::Number => ([0xb5, 0xce, 0xa8], [0x09, 0x86, 0x58]),
        HighlightScope::Type => ([0x4e, 0xc9, 0xb0], [0x26, 0x7f, 0x99]),
        HighlightScope::Function => ([0xdc, 0xdc, 0xaa], [0x79, 0x5e, 0x26]),
        HighlightScope::Operator => return design.color(ColorToken::TextSecondary),
        HighlightScope::Other => return design.color(ColorToken::TextPrimary),
    };
    rgb(if design.base() == Theme::Dark { dark } else { light }, 255)
}

fn of_look(design: &Design, look: &Look) -> Rgba8 {
    design.color(match look.tone {
        // The fonts have no slanted letters, so that italic text has a tone of its own.
        Tone::Text if look.italic => ColorToken::TextSecondary,
        Tone::Text | Tone::Code => ColorToken::TextPrimary,
        Tone::Sign | Tone::Comment | Tone::Faint => ColorToken::TextTertiary,
        Tone::Link | Tone::Tag => ColorToken::AccentText,
    })
}

/// The size and weight of the line as a whole, and the height of one line of it.
fn style_of(row: &Row) -> (RunStyle, f32) {
    let style = |size, weight, mono| RunStyle { size, weight, mono, tnum: false };
    match row.heading {
        Some(level) => {
            let size = HEADINGS[usize::from(level.clamp(1, 6)) - 1];
            (style(size, 700, false), (size * 1.35).max(LINE))
        }
        None if row.mono => (style(CODE_SIZE, 400, true), 20.0),
        None => (style(SIZE, 400, false), LINE),
    }
}

fn words(text: &str, style: RunStyle, line_height: f32, color: Rgba8, shaper: &mut Text) -> LaidRow {
    let colors = vec![(0..text.len(), color)];
    let given = Given { first: true, text: text.to_owned(), colors, ..Given::default() };
    let look = RowLook { style, line_height, width: None, indent: 0.0, tab_width: SIZE, blanks: Blanks::None };
    LaidRow::lay_out(given, &look, None, shaper)
}

impl Line {
    /// `column`: the width for the text of the note.
    pub fn lay_out(
        page: &Page<'_>,
        place: &Place,
        column: f32,
        colours: &mut CodeColours,
        composed: Option<(usize, &CompositionState)>,
        design: &Design,
        shaper: &mut Text,
    ) -> Option<Self> {
        let row = page.row(place)?;
        let (style, line_height) = style_of(&row);
        let start = row.range.start;
        let own = |range: &Range<usize>| range.start - start..range.end - start;
        let text = &page.note.text()[row.range.clone()];
        let mut colors = Vec::new();
        let mut styles = Vec::new();
        let mut marks = Vec::new();
        for (range, look) in &row.looks {
            let (range, color) = (own(range), of_look(design, look));
            colors.push((range.clone(), color));
            let size = if look.small { style.size * 0.75 } else { style.size };
            let weight = if look.bold { 700 } else { style.weight };
            let run = RunStyle { size, weight, mono: style.mono || look.mono, tnum: false };
            if run != style {
                styles.push((range.clone(), run));
            }
            let ground = look.ground.map(|ground| match ground {
                Ground::Highlight(colour) => rgb(of_highlight(colour), 90),
                Ground::Code => design.color(ColorToken::SurfaceControl),
                Ground::Tag => design.color(ColorToken::AccentRowTint),
            });
            marks.extend(ground.map(|color| Mark { range: range.clone(), look: MarkLook::Fill(color) }));
            if look.strike {
                marks.push(Mark { range: range.clone(), look: MarkLook::Strike(color) });
            }
            if look.underline {
                marks.push(Mark { range, look: MarkLook::Under(color) });
            }
        }
        if let Some((code, line)) = row.code.as_ref().and_then(|code| Some((code, code.line?))) {
            let spans = colours.line(page.note, code.block, code.number, line);
            colors = spans.iter().map(|(range, scope)| (own(range), of_scope(design, *scope))).collect();
        }
        let instead = row.instead.iter().map(|one| Instead { range: own(&one.range), shown: one.shown.clone() });
        let given = Given {
            first: true,
            start,
            text: text.to_owned(),
            breaks: row.range.end < page.note.text().len(),
            colors,
            styles,
            instead: instead.collect(),
            marks,
            ..Given::default()
        };
        let frames = row.frames.len() as f32 * FRAME;
        let mut x = frames + row.depth as f32 * LEVEL;
        let numbered = row.check.is_some() && !row.marker.is_empty();
        let code = if row.code.is_some() { CODE_PAD } else { 0.0 };
        x += code;
        if numbered {
            x += NUMBERED_BOX;
        }
        if row.icon.is_some() {
            x += ICON;
        }
        let right = if row.frames.is_empty() { code } else { FRAME + code };
        let look = RowLook {
            style,
            line_height,
            width: Some((column - x - right).max(SIZE * 4.0)),
            indent: 0.0,
            tab_width: style.size * 2.5,
            blanks: Blanks::None,
        };
        let composed = composed.map(|(at, state)| (at - start, state));
        let laid = LaidRow::lay_out(given, &look, composed, shaper);
        let faint = design.color(ColorToken::TextTertiary);
        let small = RunStyle { size: 12.0, ..style };
        let marker = (!row.marker.is_empty()).then(|| words(&row.marker, style, line_height, faint, shaper));
        let icon = row.icon.as_ref().map(|icon| {
            let color = row.frames.last().and_then(|frame| frame.colour).map_or(faint, |colour| rgb(colour, 255));
            words(icon, RunStyle { weight: 700, ..style }, line_height, color, shaper)
        });
        let language = row.code.as_ref().filter(|code| code.first && !code.language.is_empty());
        let language = language.map(|code| words(&code.language, small, 16.0, faint, shaper));
        let callouts = |edge: fn(&handshake_note_presentation::FrameLook) -> bool| {
            row.frames.iter().filter(|frame| frame.colour.is_some() && edge(frame)).count() as f32 * PAD
        };
        let heading = if row.heading.is_some() && start > 0 { 10.0 } else { 0.0 };
        let (above, below) = (callouts(|frame| frame.first) + heading, callouts(|frame| frame.last));
        let embeds: Vec<_> = if page.view == View::Source { Vec::new() } else { row.embeds.iter().map(placed(page)).collect() };
        let bare = !embeds.is_empty() && row.embeds.iter().all(|embed| embed.alone && !embed.signs);
        Some(Self { laid, marker, icon, language, x, above, below, embeds, bare, row })
    }

    /// The height of its text, without the room above and below.
    pub fn inner(&self) -> f32 {
        if self.bare { 0.0 } else if self.row.thin { THIN } else { self.laid.height().max(THIN) }
    }

    pub fn height(&self) -> f32 {
        let embeds = self.embeds.last().map_or(0.0, |last| last.rect.y1 + GAP - self.above - self.inner());
        self.above + self.inner() + embeds + self.below
    }

    /// The width for the text, and for what is embedded.
    pub fn width(&self, column: f32) -> f32 {
        (column - self.x - if self.row.frames.is_empty() { 0.0 } else { FRAME }).max(SIZE * 4.0)
    }

    /// The box of its task, from the top left of the line.
    pub fn check(&self) -> Option<Rect> {
        self.row.check.as_ref()?;
        const BOX: f32 = 16.0;
        let first = self.laid.caret(0, false).map_or(LINE, |caret| caret.h());
        Some(Rect::xywh(self.x - BOX - 7.0, self.above + (first - BOX) / 2.0, BOX, BOX))
    }

    /// The arrow that folds a callout, behind its title.
    pub fn arrow(&self) -> Option<Rect> {
        self.row.open?;
        let end = self.laid.caret(self.len(), false)?;
        Some(Rect::xywh(self.x + end.x0 + 4.0, self.above + end.y0, 20.0, end.h()))
    }

    /// The dots that change the colour of a highlight, each with the byte it stands at.
    pub fn swatches(&self) -> Vec<(usize, Rect)> {
        const DOT: f32 = 10.0;
        let made = self.row.swatches.iter().filter_map(|swatch| {
            let at = swatch.range.start - self.row.range.start;
            // The room for it ends where the highlighted text begins.
            let (from, line) = (self.laid.caret(at, true)?, self.laid.caret(swatch.range.end - self.row.range.start, false)?);
            let x = if swatch.range.is_empty() { line.x0 - DOT - 2.0 } else { from.x0 + 2.0 };
            Some((swatch.range.start, Rect::xywh(self.x + x, self.above + line.y0 + (line.h() - DOT) / 2.0, DOT, DOT)))
        });
        made.collect()
    }

    pub fn len(&self) -> usize {
        self.row.range.len()
    }

    /// Where a caret stands, from the top left of the line. `at` is a byte of the note.
    pub fn caret(&self, (at, ends): Spot) -> Option<Rect> {
        if self.bare {
            return Some(Rect::xywh(self.x, self.above, 1.0, LINE));
        }
        let own = at.clamp(self.row.range.start, self.row.range.end) - self.row.range.start;
        let rect = self.laid.composing_caret().or_else(|| self.laid.caret(own, ends))?;
        let rect = rect.translate(self.x, self.above);
        // A line that shows nothing of its text still has a place for the caret.
        Some(if rect.h() > 0.0 { rect } else { Rect::xywh(self.x, self.above, 1.0, self.inner()) })
    }

    /// The place nearest to a point from the top left of the line.
    pub fn hit(&self, at: Point) -> Spot {
        let y = (at.y - self.above).clamp(0.0, (self.laid.height() - 0.5).max(0.0));
        let (own, ends) = self.laid.hit(Point::new(at.x - self.x, y));
        (self.row.range.start + own, ends)
    }
}
