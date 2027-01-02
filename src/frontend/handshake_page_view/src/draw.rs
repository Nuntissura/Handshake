//! From blocks to the nodes of Kumihimo.

use std::collections::BTreeMap;
use std::sync::Arc;

use kumihimo_text::editor::{Face, TextEdit};
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::DisplayList;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action, Align, Axis, Builder, LayoutSpec, Node, NodeAvailability, Numeric, Paint, Role, Size};

use crate::area::{self, AreaPart};
use crate::block::{Bar, Block, Button, Card, Choice, Field, Look, Words};
use crate::grid::{self, Grid, ListPart, TablePart};
use crate::view::PageView;

/// The widest that text and fields become; longer lines read badly.
const WIDEST: f32 = 760.0;
const FIELD_WIDEST: f32 = 420.0;

/// What the blocks of a page remember between drawings, by their id.
#[derive(Default)]
pub(crate) struct Held {
    pub edits: BTreeMap<String, TextEdit>,
    pub grids: BTreeMap<String, Grid>,
    /// How many rows a list shows that takes the room that is left.
    pub room: usize,
    /// Fields go to the edge of the page.
    pub wide_fields: bool,
}

impl PageView {
    /// For a page that is one long field, such as a search bar.
    pub fn with_wide_fields(mut self) -> Self {
        self.held.wide_fields = true;
        self
    }
}

/// Text that is laid out, as wide as there was room.
pub(crate) struct Laid {
    list: Arc<DisplayList>,
    pub width: f32,
    pub height: f32,
}

/// A block whose text is laid out.
pub(crate) enum Part {
    Text(Laid),
    Message(String, String, Laid),
    Line(Vec<Words>, Option<Words>),
    Card(Card, Vec<Part>),
    Buttons(Vec<Vec<Button>>),
    Bar(Bar),
    Field(Field, f32, Option<Laid>),
    Switch(String, String, bool),
    Choice(Choice, f32),
    List(ListPart),
    Table(TablePart),
    Area(AreaPart),
}

pub(crate) fn style(look: Look) -> (TextToken, ColorToken) {
    match look {
        Look::Normal => (TextToken::Body, ColorToken::TextPrimary),
        Look::Strong => (TextToken::BodyStrong, ColorToken::TextPrimary),
        Look::Quiet => (TextToken::Body, ColorToken::TextSecondary),
        Look::Small => (TextToken::Caption, ColorToken::TextSecondary),
        Look::Code => (TextToken::Mono, ColorToken::TextSecondary),
        Look::Good => (TextToken::BodyStrong, ColorToken::StatusSuccess),
        Look::Busy => (TextToken::BodyStrong, ColorToken::StatusInfo),
        Look::Bad => (TextToken::BodyStrong, ColorToken::StatusWarning),
        Look::Found => (TextToken::BodyStrong, ColorToken::TextPrimary),
        Look::Old => (TextToken::Body, ColorToken::StatusError),
        Look::New => (TextToken::Body, ColorToken::StatusSuccess),
    }
}

pub(crate) fn lay_words(text: &mut Text, design: &Design, words: &str, font: (TextToken, ColorToken), width: f32) -> Laid {
    let found = text.style_of(font.0, 0);
    let style = RunStyle { size: found.size, weight: found.weight, mono: found.mono, tnum: found.tnum };
    let request = ParagraphRequest { wrap_width: Some(width), ..ParagraphRequest::new(words, style, found.line) };
    let mut list = DisplayList::default();
    // A refusal is kept in the diagnostics of `Text`; the page then misses these words, not its buttons.
    let height = text.paragraph(&request).map_or(found.line, |paragraph| {
        paragraph.draw(&mut list, Point::new(0.0, 0.0), 0..paragraph.lines.len(), design.color(font.1), &[]);
        paragraph.height
    });
    Laid { list: Arc::new(list), width, height }
}

fn button_width(text: &mut Text, design: &Design, button: &Button) -> f32 {
    let width = text.measure(&button.label, TextToken::Body, 0).ceil() + 2.0 * design.metric(M::SizeTabPadX);
    width.max(design.metric(M::SizeButtonMinW))
}

/// Lays out `blocks` in this width, and the fields among them.
pub(crate) fn lay_out(blocks: Vec<Block>, width: f32, design: &Design, text: &mut Text, held: &mut Held) -> Vec<Part> {
    let wide = width.min(WIDEST);
    let field_width = if held.wide_fields { width } else { width.min(FIELD_WIDEST) };
    let part = |block| match block {
        Block::Heading(words) => {
            let font = (TextToken::Heading, style(words.look).1);
            Part::Text(lay_words(text, design, &words.text, font, wide))
        }
        Block::Text(words) => Part::Text(lay_words(text, design, &words.text, style(words.look), wide)),
        Block::Message { id, words } => {
            let laid = lay_words(text, design, &words.text, style(words.look), wide);
            Part::Message(id, words.text, laid)
        }
        Block::Line(left, right) => Part::Line(left, right),
        Block::Card(mut card) => {
            let inside = std::mem::take(&mut card.blocks);
            let room = width - 2.0 * design.metric(M::SpacingS5);
            Part::Card(card, lay_out(inside, room, design, text, held))
        }
        Block::Buttons(buttons) => {
            let gap = design.metric(M::SpacingS4);
            let (mut lines, mut used) = (vec![Vec::new()], 0.0);
            for button in buttons {
                let wanted = button_width(text, design, &button);
                if used > 0.0 && used + gap + wanted > width {
                    lines.push(Vec::new());
                    used = 0.0;
                }
                used += wanted + if used > 0.0 { gap } else { 0.0 };
                lines.last_mut().expect("there is a line").push(button);
            }
            Part::Buttons(lines)
        }
        Block::Bar(bar) => Part::Bar(bar),
        Block::Field(field) | Block::Secret(field) => {
            if let Some(edit) = held.edits.get_mut(&field.id) {
                // As above: refused text is in the diagnostics.
                let _ = edit.lay_out(design, text, (field_width, design.metric(M::SizeFieldH)));
            }
            let font = (TextToken::Caption, ColorToken::StatusError);
            let error = field.error.as_ref().map(|error| lay_words(text, design, error, font, wide));
            Part::Field(field, field_width, error)
        }
        Block::Area(data) => {
            let edit = held.edits.get_mut(&data.id);
            Part::Area(area::lay_area(data, wide, design, text, edit))
        }
        Block::Switch { id, name, on } => Part::Switch(id, name, on),
        Block::Choice(choice) => Part::Choice(choice, field_width),
        Block::List(list) => {
            let grid = held.grids.entry(list.id.clone()).or_default();
            Part::List(grid::lay_list(list, width, held.room, design, text, grid))
        }
        Block::Table(table) => {
            let grid = held.grids.entry(table.id.clone()).or_default();
            let part = grid::lay_table(table, width, held.room, design, grid);
            if let Some(edit) = held.edits.get_mut(&grid::cell_edit(part.id())) {
                let _ = edit.lay_out(design, text, (part.column_width(grid, design), design.metric(M::SizeFieldH)));
            }
            Part::Table(part)
        }
    };
    blocks.into_iter().map(part).collect()
}

pub(crate) fn column(gap: f32, pad: f32) -> LayoutSpec {
    let pad = [pad; 4];
    LayoutSpec { axis: Axis::Column, w: Size::Fill, h: Size::Hug, gap, pad, cross: Align::Start, ..LayoutSpec::default() }
}

pub(crate) fn row(gap: f32) -> LayoutSpec {
    LayoutSpec { axis: Axis::Row, w: Size::Fill, h: Size::Hug, gap, ..LayoutSpec::default() }
}

pub(crate) fn label(words: &str, token: TextToken, color: Option<ColorToken>) -> Node {
    let paint = Paint::Label { text: words.to_owned(), token, weight: 0, color, align: Align::Start, ellipsis: true };
    Node::deco().paint(paint).size(Size::Hug, Size::Hug)
}

pub(crate) fn words(b: &mut Builder<'_>, laid: &Laid) {
    let size = (Size::Fixed(laid.width), Size::Fixed(laid.height));
    b.leaf(Node::deco().paint(Paint::Drawn(laid.list.clone())).size(size.0, size.1));
}

pub(crate) fn message(b: &mut Builder<'_>, id: &str, text: &str, laid: &Laid) {
    b.begin(Node::new(id, Role::Status).label(text));
    words(b, laid);
    b.end();
}

/// Like the button of Kumihimo, with a name of its own for a screen reader and the reason why it is off.
pub(crate) fn button(b: &mut Builder<'_>, button: &Button, kind: StyleKind) {
    let d = b.design();
    let pad = d.metric(M::SizeTabPadX);
    let layout = LayoutSpec {
        h: Size::Fixed(d.metric(M::SizeButtonH)),
        pad: [pad, 0.0, pad, 0.0],
        main: Align::Center,
        min_w: d.metric(M::SizeButtonMinW),
        ..LayoutSpec::default()
    };
    let why = button.disabled.as_ref().map(|why| NodeAvailability {
        state: "disabled".to_owned(),
        reason_text: Some(why.clone()),
        ..NodeAvailability::default()
    });
    let mut node = Node::new(button.id.as_str(), Role::Button)
        .label(button.name.as_str())
        .actions(&[Action::Click, Action::Focus])
        .layout(layout)
        .paint(Paint::Surface { kind, radius: d.metric(M::RadiusR1Control) })
        .availability(why);
    if let Some(on) = button.on {
        node = node.value(if on { "on" } else { "off" });
    }
    b.begin(node.flags(|flags| {
        flags.disabled = button.disabled.is_some();
        flags.toggled = button.on == Some(true);
    }));
    b.leaf(label(&button.label, TextToken::Body, None).size(Size::Hug, Size::Fill));
    b.end();
}

pub(crate) fn field(b: &mut Builder<'_>, edit: &TextEdit, id: &str, name: &str, hint: &str, width: f32) {
    let size = (width, b.design().metric(M::SizeFieldH));
    text_field(b, edit, id, name, hint, size);
}

pub(crate) fn text_field(b: &mut Builder<'_>, edit: &TextEdit, id: &str, name: &str, hint: &str, size: (f32, f32)) {
    let focused = b.interaction().focused.as_deref() == Some(id);
    let face = Face { id, label: name, placeholder: hint, focused, caret_on: true, reason: None };
    edit.view(b, &face, size);
}

pub(crate) fn parts(b: &mut Builder<'_>, parts: &[Part], held: &Held) {
    for part in parts {
        draw(b, part, held);
    }
}

fn draw(b: &mut Builder<'_>, part: &Part, held: &Held) {
    let d = b.design();
    match part {
        Part::Text(laid) => words(b, laid),
        Part::Message(id, text, laid) => message(b, id, text, laid),
        Part::Line(left, right) => {
            b.begin(Node::deco().layout(row(d.metric(M::SpacingS4))));
            for words in left {
                let (token, color) = style(words.look);
                b.leaf(label(&words.text, token, Some(color)));
            }
            b.leaf(Node::deco().size(Size::Fill, Size::Fixed(0.0)));
            if let Some(words) = right {
                let (token, color) = style(words.look);
                b.leaf(label(&words.text, token, Some(color)));
            }
            b.end();
        }
        Part::Card(card, inside) => {
            let border = Some(ColorToken::EdgeSubtle);
            let radius = d.metric(M::RadiusR2Field);
            let node = Node::new(card.id.as_str(), Role::Group)
                .label(card.name.as_str())
                .value(card.value.as_str())
                .layout(column(d.metric(M::SpacingS3), d.metric(M::SpacingS5)))
                .paint(Paint::Round { fill: Some(ColorToken::SurfaceRaised), radius, border });
            b.begin(node);
            parts(b, inside, held);
            b.end();
        }
        Part::Buttons(lines) => {
            for line in lines {
                b.begin(Node::deco().layout(row(d.metric(M::SpacingS4))));
                for one in line {
                    button(b, one, if one.on.is_some() { StyleKind::Ghost } else { StyleKind::Control });
                }
                b.end();
            }
        }
        Part::Bar(data) => bar(b, data),
        Part::Field(data, width, error) => {
            if let Some(edit) = held.edits.get(&data.id) {
                field(b, edit, &data.id, &data.name, &data.hint, *width);
            }
            if let Some(error) = error {
                words(b, error);
            }
        }
        Part::Area(part) => {
            if let Some(edit) = held.edits.get(part.id()) {
                area::draw_area(b, part, edit);
            }
        }
        Part::Switch(id, name, on) => tick(b, id, name, *on, true),
        Part::Choice(data, width) => choice(b, data, *width),
        Part::List(part) => {
            if let Some(grid) = held.grids.get(part.id()) {
                grid::draw_list(b, part, grid);
            }
        }
        Part::Table(part) => {
            if let Some(grid) = held.grids.get(part.id()) {
                grid::draw_table(b, part, grid, held.edits.get(&grid::cell_edit(part.id())));
            }
        }
    }
}

fn bar(b: &mut Builder<'_>, bar: &Bar) {
    const WIDTH: f32 = 240.0;
    const HEIGHT: f32 = 6.0;
    let d = b.design();
    let part = if bar.part.is_finite() { bar.part.clamp(0.0, 1.0) } else { 0.0 };
    let round = |fill| Paint::Round { fill: Some(fill), radius: HEIGHT / 2.0, border: None };
    let mut node = Node::new(bar.id.as_str(), Role::Status)
        .label(bar.name.as_str())
        .value(bar.text.as_str())
        .layout(row(d.metric(M::SpacingS4)));
    node.numeric = Some(Numeric { value: f64::from(part), min: 0.0, max: 1.0, step: 0.01 });
    b.begin(node);
    b.begin(Node::deco().size(Size::Fixed(WIDTH), Size::Fixed(HEIGHT)).paint(round(ColorToken::SurfaceRailTrack)));
    b.leaf(Node::deco().at(Rect::xywh(0.0, 0.0, WIDTH * part, HEIGHT)).paint(round(ColorToken::AccentBase)));
    b.end();
    b.leaf(label(&bar.text, TextToken::Value, Some(ColorToken::TextSecondary)));
    b.end();
}

/// A box to tick. Its name stands beside it when it is `named`; in a row of a list the row says it and has the focus.
pub(crate) fn tick(b: &mut Builder<'_>, id: &str, name: &str, on: bool, named: bool) {
    const BOX: f32 = 14.0;
    const MARK: f32 = 8.0;
    let d = b.design();
    let layout = LayoutSpec { h: Size::Fixed(d.metric(M::SizeButtonH)), gap: d.metric(M::SpacingS4), ..LayoutSpec::default() };
    let node = Node::new(id, Role::CheckBox)
        .label(name)
        .value(if on { "on" } else { "off" })
        .actions(if named { &[Action::Click, Action::Focus] } else { &[Action::Click] })
        // Selected is what a screen reader hears as checked; the box shows it.
        .flags(|flags| flags.selected = on)
        .layout(layout);
    b.begin(node);
    let round = |fill, radius, border| Paint::Round { fill: Some(fill), radius, border };
    let focused = b.interaction().focus_visible && b.interaction().focused.as_deref() == Some(id);
    let border = Some(if focused { ColorToken::FocusRing } else { ColorToken::EdgeControl });
    b.begin(Node::deco().size(Size::Fixed(BOX), Size::Fixed(BOX)).paint(round(ColorToken::SurfaceField, 3.0, border)));
    if on {
        let gap = (BOX - MARK) / 2.0;
        b.leaf(Node::deco().at(Rect::xywh(gap, gap, MARK, MARK)).paint(round(ColorToken::AccentBase, 2.0, None)));
    }
    b.end();
    if named {
        b.leaf(label(name, TextToken::Body, Some(ColorToken::TextPrimary)));
    }
    b.end();
}

fn choice(b: &mut Builder<'_>, choice: &Choice, width: f32) {
    let d = b.design();
    let chosen = choice.options.get(choice.chosen).map_or("", String::as_str);
    let pad = d.metric(M::SpacingS4);
    let layout = LayoutSpec {
        w: Size::Fixed(width),
        h: Size::Fixed(d.metric(M::SizeFieldH)),
        pad: [pad, 0.0, pad, 0.0],
        ..LayoutSpec::default()
    };
    let node = Node::new(choice.id.as_str(), Role::ComboBox)
        .label(choice.name.as_str())
        .value(chosen)
        .actions(&[Action::Click, Action::Focus, Action::Expand])
        .layout(layout)
        .paint(Paint::Surface { kind: StyleKind::Field, radius: d.metric(M::RadiusR2Field) });
    b.begin(node);
    b.leaf(label(chosen, TextToken::Body, None).size(Size::Fill, Size::Fill));
    b.leaf(label("\u{25BE}", TextToken::Body, Some(ColorToken::TextSecondary)).size(Size::Hug, Size::Fill));
    b.end();
}
