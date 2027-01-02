//! The buttons and sliders under a picture or a video.

use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::accessibility::RequestData;
use handshake_shell_part::{PartAction, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::{ColorToken, TextToken};
use kumihimo_ui::tree::Action as Does;
use kumihimo_ui::tree::{Align, Axis, Interaction, LayoutSpec, Node, Numeric, Paint, Panel, PanelInputs, Role, Size};
use kumihimo_ui::widgets::button;

const DESCRIBED: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Item {
    /// The id and what stands on it.
    Button(&'static str, String),
    Slider { id: &'static str, name: &'static str, value: f64, max: f64, step: f64, shown: String, wide: Option<f32> },
    /// The id and the words.
    Words(&'static str, String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Did {
    Pressed(&'static str),
    Slid(&'static str, f64),
}

#[derive(Default)]
pub(super) struct Strip {
    items: Vec<Item>,
    revision: u64,
    area: Rect,
    panel: Panel,
    interaction: Interaction,
    /// The slider that the pointer holds.
    held: Option<&'static str>,
}

impl Strip {
    pub fn take(&mut self, items: Vec<Item>) {
        if self.items != items {
            self.items = items;
            self.revision += 1;
        }
    }

    pub fn draw(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        self.area = area;
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &self.interaction,
            viewport: area,
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let (gap, high) = (frame.design.metric(M::SpacingS4), frame.design.metric(M::SizeButtonH));
        let items = &self.items;
        let built = self.panel.update_with(inputs, frame.text, |b| {
            let row = LayoutSpec {
                axis: Axis::Row,
                w: Size::Fixed(area.w()),
                h: Size::Fixed(area.h()),
                gap,
                pad: [gap, 0.0, gap, 0.0],
                cross: Align::Center,
                main: Align::Center,
                ..LayoutSpec::default()
            };
            let strip = Node::new("text.view", Role::Toolbar).label("Controls").layout(row);
            b.begin(strip.paint(Paint::Fill(ColorToken::SurfaceStrip)).flags(|flags| flags.clip = true));
            for item in items {
                match item {
                    Item::Button(id, text) => button(b, id, text, true),
                    Item::Words(id, text) => {
                        let paint = Paint::Label {
                            text: text.as_str().into(),
                            token: TextToken::Body,
                            weight: 0,
                            color: Some(ColorToken::TextSecondary),
                            align: Align::Start,
                            ellipsis: false,
                        };
                        b.leaf(Node::new(*id, Role::Label).label(text.as_str()).paint(paint).size(Size::Hug, Size::Fixed(high)));
                    }
                    Item::Slider { id, name, value, max, step, shown, wide } => {
                        let part = if *max > 0.0 { (value / max).clamp(0.0, 1.0) as f32 } else { 0.0 };
                        let mut rail = Node::new(*id, Role::Slider)
                            .label(*name)
                            .value(shown.as_str())
                            .actions(&[Does::Increment, Does::Decrement, Does::SetValue])
                            .size(wide.map_or(Size::Fill, Size::Fixed), Size::Fixed(high))
                            .paint(Paint::Rail { frac: part, soft: (0.0, 1.0) });
                        rail.numeric = Some(Numeric { value: *value, min: 0.0, max: *max, step: *step });
                        b.leaf(rail);
                    }
                }
            }
            b.end();
        });
        debug_assert!(built.is_ok(), "{built:?}");
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
    }

    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at)
    }

    fn bounds(&self, id: &str) -> Option<Rect> {
        let tree = self.panel.tree();
        Some(tree.get(tree.find(id)?).bounds)
    }

    /// Where the pointer puts the slider that it holds.
    fn slid(&self, id: &'static str, at: Point) -> Option<Did> {
        let bounds = self.bounds(id)?;
        let max = self.items.iter().find_map(|item| match item {
            Item::Slider { id: own, max, .. } if *own == id => Some(*max),
            _ => None,
        })?;
        let part = f64::from(((at.x - bounds.x0) / bounds.w().max(1.0)).clamp(0.0, 1.0));
        Some(Did::Slid(id, part * max))
    }

    /// True while a slider is held: the pointer then belongs to it wherever it is.
    pub fn holds(&self) -> bool {
        self.held.is_some()
    }

    pub fn input(&mut self, input: &PartInput<'_>) -> Option<Did> {
        match input {
            PartInput::PointerMoved { at, .. } => {
                if let Some(held) = self.held {
                    return self.slid(held, *at);
                }
                self.interaction.pointer_move(self.panel.tree(), *at);
            }
            PartInput::PointerLeft => self.interaction.hovered = None,
            PartInput::PointerDown { at, button: PointerButton::Primary, .. } => {
                let sliders = self.items.iter().filter_map(|item| match item {
                    Item::Slider { id, .. } => Some(*id),
                    _ => None,
                });
                self.held = sliders.into_iter().find(|id| self.bounds(id).is_some_and(|bounds| bounds.contains(*at)));
                if let Some(held) = self.held {
                    return self.slid(held, *at);
                }
                self.interaction.pointer_down(self.panel.tree(), *at);
            }
            PartInput::PointerUp { at, button: PointerButton::Primary, .. } => {
                if self.held.take().is_some() {
                    return None;
                }
                let pressed = self.interaction.pointer_up(self.panel.tree(), *at)?;
                self.interaction.focused = None;
                return self.items.iter().find_map(|item| match item {
                    Item::Button(id, _) if *id == pressed => Some(Did::Pressed(id)),
                    _ => None,
                });
            }
            PartInput::Focus(false) => self.held = None,
            _ => {}
        }
        None
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        tree.panel(&self.panel.semantic(DESCRIBED));
    }

    /// What an assistive tool or a model asked; `None` when it was for something else.
    pub fn action(&self, action: &PartAction<'_>) -> Option<Option<Did>> {
        self.items.iter().find_map(|item| match item {
            Item::Button(id, _) if action.is_for(id) => {
                Some((action.action == Action::Click).then_some(Did::Pressed(id)))
            }
            Item::Slider { id, value, max, step, .. } if action.is_for(id) => {
                let to = match (action.action, action.data) {
                    (Action::Increment, _) => Some(value + step),
                    (Action::Decrement, _) => Some(value - step),
                    (Action::SetValue, Some(RequestData::NumericValue(to))) => Some(*to),
                    _ => None,
                };
                Some(to.map(|to| Did::Slid(id, to.clamp(0.0, *max))))
            }
            _ => None,
        })
    }
}
