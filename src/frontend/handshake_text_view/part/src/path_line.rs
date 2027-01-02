//! The path above the text: folders, file, and the symbols around the cursor. A press shows what stands beside a step.

use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::{PartAction, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use handshake_text_view_session::Step;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::Action as Does;
use kumihimo_ui::tree::{Align, Axis, Interaction, LayoutSpec, Node, Paint, Panel, PanelInputs, Role, Size};

const DESCRIBED: usize = 128;
const BETWEEN: &str = "\u{203a}";

fn id(step: usize) -> String {
    format!("text.path.{step}")
}

#[derive(Default)]
pub(crate) struct PathLine {
    steps: Vec<Step>,
    /// The steps before this one do not fit.
    first: usize,
    revision: u64,
    area: Rect,
    panel: Panel,
    interaction: Interaction,
}

impl PathLine {
    pub fn take(&mut self, steps: Vec<Step>) {
        if self.steps != steps {
            self.steps = steps;
            self.revision += 1;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn step(&self, at: usize) -> Option<&Step> {
        self.steps.get(at)
    }

    pub fn draw(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        self.area = area;
        if area.w() <= 0.0 || area.h() <= 0.0 {
            return;
        }
        let (pad, token) = (frame.design.metric(M::SpacingS4) / 2.0, TextToken::Caption);
        let between = frame.text.measure(BETWEEN, token, 0).ceil();
        // The end of the path says the most, so the start is left out when there is no room.
        let mut room = area.w() - 2.0 * pad;
        let mut first = self.steps.len();
        for step in self.steps.iter().rev() {
            room -= frame.text.measure(&step.text, token, 0).ceil() + 2.0 * pad + between;
            if room < 0.0 && first < self.steps.len() {
                break;
            }
            first -= 1;
        }
        if self.first != first {
            self.first = first;
            self.revision += 1;
        }
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &self.interaction,
            viewport: area,
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let words = |text: &str, color| Paint::Label {
            text: text.into(),
            token,
            weight: 0,
            color: Some(color),
            align: Align::Start,
            ellipsis: false,
        };
        let row = |w, pad| LayoutSpec { axis: Axis::Row, w, h: Size::Fill, pad: [pad, 0.0, pad, 0.0], ..LayoutSpec::default() };
        let steps = &self.steps;
        let built = self.panel.update_with(inputs, frame.text, |b| {
            let line = LayoutSpec { h: Size::Fixed(area.h()), ..row(Size::Fixed(area.w()), pad) };
            let line = Node::new("text.path", Role::Toolbar).label("Path of the text").layout(line);
            b.begin(line.paint(Paint::Fill(ColorToken::SurfacePanel)).flags(|flags| flags.clip = true));
            for (at, step) in steps.iter().enumerate().skip(first) {
                if at > first {
                    b.leaf(Node::deco().paint(words(BETWEEN, ColorToken::TextDisabled)).size(Size::Hug, Size::Fill));
                }
                let button = Node::new(id(at), Role::Button).label(step.text.as_str()).actions(&[Does::Click]);
                b.begin(button.layout(row(Size::Hug, pad)).paint(Paint::Surface { kind: StyleKind::Row, radius: 0.0 }));
                b.leaf(Node::deco().paint(words(&step.text, ColorToken::TextSecondary)).size(Size::Hug, Size::Fill));
                b.end();
            }
            b.end();
        });
        debug_assert!(built.is_ok(), "{built:?}");
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
    }

    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at)
    }

    pub fn leave(&mut self) {
        self.interaction.hovered = None;
    }

    /// The pointer over it; gives the step that was pressed.
    pub fn input(&mut self, input: &PartInput<'_>) -> Option<usize> {
        match input {
            PartInput::PointerMoved { at, .. } => {
                self.interaction.pointer_move(self.panel.tree(), *at);
            }
            PartInput::PointerDown { at, button: PointerButton::Primary, .. } => {
                self.interaction.pointer_down(self.panel.tree(), *at);
            }
            PartInput::PointerUp { at, button: PointerButton::Primary, .. } => {
                let pressed = self.interaction.pointer_up(self.panel.tree(), *at)?;
                self.interaction.focused = None;
                return (0..self.steps.len()).find(|step| id(*step) == pressed);
            }
            _ => {}
        }
        None
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        tree.panel(&self.panel.semantic(DESCRIBED));
    }

    /// What an assistive tool or a model asked.
    pub fn action(&self, action: &PartAction<'_>) -> Option<usize> {
        let step = (0..self.steps.len()).find(|step| action.is_for(&id(*step)))?;
        (action.action == Action::Click).then_some(step)
    }
}
