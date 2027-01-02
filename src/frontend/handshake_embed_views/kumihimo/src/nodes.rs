//! Pieces that several drawings use.

use std::sync::Arc;

use handshake_embed_views_model::Picture;
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::{DisplayList, ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken};
use kumihimo_ui::tree::{Action, Align, Axis, Builder, LayoutSpec, Node, Paint, Role, Size};

/// Words that are laid out in the width there is.
pub struct Laid {
    pub list: Arc<DisplayList>,
    pub width: f32,
    pub height: f32,
}

pub fn style(text: &Text, token: TextToken) -> (RunStyle, f32) {
    let found = text.style_of(token, 0);
    (RunStyle { size: found.size, weight: found.weight, mono: found.mono, tnum: found.tnum }, found.line)
}

pub fn lay(text: &mut Text, design: &Design, words: &str, token: TextToken, color: ColorToken, width: f32) -> Laid {
    let (run, line) = style(text, token);
    let request = ParagraphRequest { wrap_width: Some(width.max(1.0)), ..ParagraphRequest::new(words, run, line) };
    let mut list = DisplayList::default();
    // A refusal is kept in the diagnostics of `Text`.
    let height = text.paragraph(&request).map_or(line, |paragraph| {
        paragraph.draw(&mut list, Point::new(0.0, 0.0), 0..paragraph.lines.len(), design.color(color), &[]);
        paragraph.height
    });
    Laid { list: Arc::new(list), width, height }
}

/// Words with a name for a screen reader, which reads them from there.
pub fn words(b: &mut Builder<'_>, id: String, role: Role, text: &str, laid: &Laid) {
    b.begin(Node::new(id, role).label(text));
    b.leaf(Node::deco().paint(Paint::Drawn(laid.list.clone())).size(Size::Fixed(laid.width), Size::Fixed(laid.height)));
    b.end();
}

pub fn column(b: &Builder<'_>) -> LayoutSpec {
    let gap = b.design().metric(M::SpacingS4);
    LayoutSpec { axis: Axis::Column, w: Size::Fill, h: Size::Hug, gap, cross: Align::Start, ..LayoutSpec::default() }
}

pub fn row(b: &Builder<'_>) -> LayoutSpec {
    let gap = b.design().metric(M::SpacingS4);
    LayoutSpec { axis: Axis::Row, w: Size::Fill, h: Size::Hug, gap, ..LayoutSpec::default() }
}

/// A frame around what is not a picture, so that it is not taken for the text of the note.
pub fn card(b: &Builder<'_>) -> Node {
    let d = b.design();
    let pad = [d.metric(M::SpacingS5); 4];
    let paint = Paint::Round {
        fill: Some(ColorToken::SurfaceRaised),
        radius: d.metric(M::RadiusR2Field),
        border: Some(ColorToken::EdgeSubtle),
    };
    Node::deco().layout(LayoutSpec { pad, ..column(b) }).paint(paint)
}

pub fn label(text: &str, token: TextToken, color: ColorToken) -> Node {
    let paint = Paint::Label { text: text.to_owned(), token, weight: 0, color: Some(color), align: Align::Start, ellipsis: true };
    Node::deco().paint(paint).size(Size::Hug, Size::Hug)
}

/// A picture, or its empty place. `click`: a click does something with it.
pub fn picture(b: &mut Builder<'_>, id: &str, name: &str, picture: &Picture, click: bool) {
    let (width, height) = (picture.width, picture.height);
    let paint = match picture.image {
        Some(image) => {
            let mut list = DisplayList::default();
            list.push(Prim::Image { rect: Rect::xywh(0.0, 0.0, width, height), image: ImageId(image) });
            Paint::Drawn(Arc::new(list))
        }
        None => Paint::Fill(ColorToken::SurfaceRaised),
    };
    let mut node = Node::new(id, Role::Image).label(name).size(Size::Fixed(width), Size::Fixed(height)).paint(paint);
    if click {
        node = node.actions(&[Action::Click, Action::Focus]);
    }
    if picture.image.is_none() {
        node = node.value("Loading");
    }
    b.begin(node);
    let ui = b.interaction();
    if ui.focus_visible && ui.focused.as_deref() == Some(id) {
        let ring = Paint::Round { fill: None, radius: 0.0, border: Some(ColorToken::FocusRing) };
        b.leaf(Node::deco().at(Rect::xywh(0.0, 0.0, width, height)).paint(ring));
    }
    b.end();
}
