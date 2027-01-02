//! The list of a choice, open above the page.

use kumihimo_ui::controls::Key;
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::geom::Rect;
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action, Axis, Builder, LayoutSpec, Node, Paint, Role, Size};

use crate::block::Choice;
use crate::draw;

/// More options than this scroll.
const SHOWN: usize = 12;

pub(crate) struct Open {
    pub choice: Choice,
    /// The option that the keys are at.
    pub at: usize,
    first: usize,
}

impl Open {
    pub fn new(choice: Choice) -> Self {
        let at = choice.chosen.min(choice.options.len().saturating_sub(1));
        let mut open = Self { choice, at, first: 0 };
        open.follow();
        open
    }

    fn follow(&mut self) {
        self.first = self.first.clamp((self.at + 1).saturating_sub(SHOWN), self.at);
    }

    pub fn option_id(&self, option: usize) -> String {
        format!("{}.option-{option}", self.choice.id)
    }

    /// The option with this id.
    pub fn option(&self, id: &str) -> Option<usize> {
        (self.first..self.end()).find(|option| self.option_id(*option) == id)
    }

    fn end(&self) -> usize {
        (self.first + SHOWN).min(self.choice.options.len())
    }

    pub fn scroll(&mut self, down: bool) {
        let last = self.choice.options.len().saturating_sub(SHOWN);
        self.first = if down { (self.first + 3).min(last) } else { self.first.saturating_sub(3) };
    }

    /// Moves with a key. False: the key is not for a list.
    pub fn key(&mut self, key: Key) -> bool {
        let last = self.choice.options.len().saturating_sub(1);
        self.at = match key {
            Key::Up => self.at.saturating_sub(1),
            Key::Down => (self.at + 1).min(last),
            Key::PageUp => self.at.saturating_sub(SHOWN),
            Key::PageDown => (self.at + SHOWN).min(last),
            Key::Home => 0,
            Key::End => last,
            // The next one that begins with this letter.
            Key::Char(typed) => {
                let begins = |option: &usize| {
                    let first = self.choice.options[*option].chars().next();
                    first.is_some_and(|first| first.to_lowercase().eq(typed.to_lowercase()))
                };
                let found = (self.at + 1..=last).chain(0..self.at.min(last)).find(begins);
                found.unwrap_or(self.at)
            }
            _ => return false,
        };
        self.follow();
        true
    }

    /// Under the field at `field`, or above it where there is more room.
    pub fn draw(&self, b: &mut Builder<'_>, design: &Design, field: Rect, height: f32) {
        let row = design.metric(M::SizeMenuItemH);
        let pad = design.metric(M::SpacingS2);
        let tall = row * (self.end() - self.first) as f32 + 2.0 * pad;
        let under = field.y1 + tall <= height || field.y0 < height - field.y1;
        let top = if under { field.y1 } else { field.y0 - tall };
        let node = Node::new(format!("{}.options", self.choice.id), Role::Menu)
            .label(self.choice.name.as_str())
            .layout(draw::column(0.0, pad))
            .paint(Paint::Round {
                fill: Some(ColorToken::SurfaceRaised),
                radius: design.metric(M::RadiusR2Field),
                border: Some(ColorToken::EdgeControl),
            })
            .at(Rect::xywh(field.x0, top, field.w(), tall));
        b.begin(node);
        for option in self.first..self.end() {
            let words = &self.choice.options[option];
            let side = design.metric(M::SpacingS4);
            let layout = LayoutSpec {
                axis: Axis::Row,
                w: Size::Fill,
                h: Size::Fixed(row),
                pad: [side, 0.0, side, 0.0],
                ..LayoutSpec::default()
            };
            let item = Node::new(self.option_id(option), Role::MenuItem)
                .label(words.as_str())
                .value(if option == self.choice.chosen { "chosen" } else { "" })
                .actions(&[Action::Click, Action::Focus])
                .flags(|flags| (flags.focusable, flags.selected) = (false, option == self.at))
                .layout(layout)
                .paint(Paint::Surface { kind: StyleKind::Row, radius: 0.0 });
            b.begin(item);
            b.leaf(draw::label(words, TextToken::Body, None).size(Size::Fill, Size::Fill));
            b.end();
        }
        b.end();
    }
}
