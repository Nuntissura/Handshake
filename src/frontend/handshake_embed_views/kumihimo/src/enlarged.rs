//! A picture at its full size, above the page.

use handshake_embed_views_model::{Enlarged, View, ENLARGED_MARGIN};
use kumihimo_ui::display::{DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::semantic::Semantic;
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken};
use kumihimo_ui::tree::{Action, Align, Axis, LayoutSpec, Node, Role, Size, Tree};
use kumihimo_ui::widgets::button;

use crate::nodes::{label, lay, picture, words};
use crate::{Around, Drawn};

/// How much of the page shows through.
const COVER: u8 = 235;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnlargedAct {
    Close,
    Retry,
}

#[derive(Default)]
pub struct EnlargedView {
    drawn: Drawn<EnlargedAct>,
    shown: Option<Enlarged>,
}

impl EnlargedView {
    /// Draws it over the whole page, from its top left corner. The page closes it on Escape.
    pub fn draw(&mut self, enlarged: &Enlarged, page: (f32, f32), around: &Around<'_>, text: &mut Text, list: &mut DisplayList) {
        if self.shown.as_ref() != Some(enlarged) {
            self.shown = Some(enlarged.clone());
            self.drawn.revision += 1;
        }
        let id = |name: &str| format!("{}.{name}", around.id);
        let tile = &enlarged.tile;
        let failed = match &tile.view {
            View::Failed(failure) => Some(failure),
            _ => None,
        };
        let retry = failed.is_some_and(|failure| failure.retry);
        // The place beside the picture closes it too.
        self.drawn.acts = vec![(id("enlarged"), EnlargedAct::Close), (id("enlarged-close"), EnlargedAct::Close)];
        if retry {
            self.drawn.acts.push((id("enlarged-retry"), EnlargedAct::Retry));
        }
        let said = match &tile.view {
            View::Ready(_) => None,
            View::Loading => Some((format!("Loading {}", tile.name), ColorToken::TextSecondary)),
            View::Failed(failure) => Some((failure.why.clone(), ColorToken::StatusError)),
        };
        let wide = (page.0 - 2.0 * ENLARGED_MARGIN).max(1.0);
        let said = said.map(|(said, color)| {
            let laid = lay(text, around.design, &said, TextToken::Body, color, wide);
            (said, laid)
        });
        self.drawn.update(around, page, text, |b| {
            let whole = LayoutSpec { axis: Axis::Column, w: Size::Fill, h: Size::Fill, ..LayoutSpec::default() };
            b.begin(Node::new(id("enlarged"), Role::Region).label(tile.name.as_str()).actions(&[Action::Click]).layout(whole));
            let side = (ENLARGED_MARGIN / 2.0).round();
            let top = LayoutSpec {
                w: Size::Fill,
                h: Size::Fixed(ENLARGED_MARGIN),
                pad: [side, 0.0, side, 0.0],
                ..LayoutSpec::default()
            };
            b.begin(Node::deco().layout(top));
            b.leaf(label(&tile.name, TextToken::BodyStrong, ColorToken::TextPrimary).size(Size::Fill, Size::Hug));
            button(b, &id("enlarged-close"), "Close", true);
            b.end();
            let middle = LayoutSpec {
                axis: Axis::Column,
                w: Size::Fill,
                h: Size::Fill,
                gap: side,
                pad: [ENLARGED_MARGIN, 0.0, ENLARGED_MARGIN, ENLARGED_MARGIN],
                main: Align::Center,
                ..LayoutSpec::default()
            };
            b.begin(Node::deco().layout(middle));
            if let View::Ready(shown) = &tile.view {
                picture(b, &id("enlarged-picture"), &tile.name, shown, false);
            }
            if let Some((said, laid)) = &said {
                words(b, id("enlarged-message"), Role::Status, said, laid);
            }
            if retry {
                button(b, &id("enlarged-retry"), "Try again", true);
            }
            b.end();
            b.end();
        });
        let mut cover = around.design.color(ColorToken::SurfaceFrame);
        cover.a = COVER;
        list.push(Prim::Rect { rect: Rect::xywh(0.0, 0.0, page.0, page.1), color: cover });
        self.drawn.draw(Point::new(0.0, 0.0), list);
    }

    /// For the pointer and the keyboard; while it is shown, nothing of the page below gets them.
    pub fn tree(&self) -> &Tree {
        self.drawn.panel.tree()
    }

    pub fn act(&self, author_id: &str) -> Option<EnlargedAct> {
        self.drawn.act(author_id)
    }

    pub fn act_of_node(&self, node: u64) -> Option<EnlargedAct> {
        self.drawn.act_of_node(node)
    }

    pub fn semantic(&self) -> Semantic {
        self.drawn.semantic(Point::new(0.0, 0.0))
    }
}
