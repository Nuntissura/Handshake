//! What is known about the file in front, under its text. A press on a word changes what it says.

use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::{PartAction, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use kumihimo_ui::tree::Action as Does;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Align, Axis, Interaction, LayoutSpec, Node, Paint, Panel, PanelInputs, Role, Size};

const DESCRIBED: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum About {
    /// Whether a table is shown as one or as text.
    View,
    Place,
    Indent,
    Encoding,
    Eol,
    Language,
}

impl About {
    const ALL: [Self; 6] = [Self::View, Self::Place, Self::Indent, Self::Encoding, Self::Eol, Self::Language];

    fn id(self) -> &'static str {
        match self {
            Self::View => "text.status.view",
            Self::Place => "text.status.place",
            Self::Indent => "text.status.indent",
            Self::Encoding => "text.status.encoding",
            Self::Eol => "text.status.line-ends",
            Self::Language => "text.status.language",
        }
    }

    /// What a press does, for a screen reader.
    fn does(self) -> &'static str {
        match self {
            Self::View => "change between table and text",
            Self::Place => "go to a line",
            Self::Indent => "change the indent",
            Self::Encoding => "change the encoding",
            Self::Eol => "change the line ends",
            Self::Language => "change the language",
        }
    }
}

#[derive(Default)]
pub(crate) struct Status {
    /// At the left: whether it is saved, and where it is.
    left: String,
    /// Who changed the line of the cursor last.
    author: String,
    right: Vec<(About, String)>,
    revision: u64,
    area: Rect,
    panel: Panel,
    interaction: Interaction,
}

impl Status {
    pub fn take(&mut self, left: String, author: String, right: Vec<(About, String)>) {
        if self.left != left || self.author != author || self.right != right {
            (self.left, self.author, self.right) = (left, author, right);
            self.revision += 1;
        }
    }

    pub fn draw(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        self.area = area;
        if area.w() <= 0.0 || area.h() <= 0.0 {
            return;
        }
        let pad = frame.design.metric(M::SpacingS4);
        let token = TextToken::Caption;
        let taken: f32 = self.right.iter().map(|(_, text)| frame.text.measure(text, token, 0).ceil() + 2.0 * pad).sum();
        // The author gives way first: it has at most half of what the rest leaves.
        let room = ((area.w() - taken) / 2.0 - 2.0 * pad).max(1.0);
        let author = frame.text.measure(&self.author, token, 0).ceil().min(room);
        let taken = if self.author.is_empty() { taken } else { taken + author + 2.0 * pad };
        // The state stands first, and the end of the path, with the name, stays readable.
        let fits = frame.text.ellipsize_middle(&self.left, token, 0, (area.w() - taken - 2.0 * pad - 1.0).max(1.0));
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &self.interaction,
            viewport: area,
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let (left, by, right) = (&self.left, &self.author, &self.right);
        let words = |text: &str, fill: bool| {
            let paint = Paint::Label {
                text: text.into(),
                token,
                weight: 0,
                color: Some(ColorToken::TextSecondary),
                align: Align::Start,
                ellipsis: fill,
            };
            (paint, if fill { Size::Fill } else { Size::Hug })
        };
        let row = |w, pad| LayoutSpec { axis: Axis::Row, w, h: Size::Fill, pad: [pad, 0.0, pad, 0.0], ..LayoutSpec::default() };
        let built = self.panel.update_with(inputs, frame.text, |b| {
            let strip = LayoutSpec { h: Size::Fixed(area.h()), ..row(Size::Fixed(area.w()), 0.0) };
            let strip = Node::new("text.status", Role::Status).label("About this file").layout(strip);
            b.begin(strip.paint(Paint::Fill(ColorToken::SurfaceStrip)).flags(|flags| flags.clip = true));
            b.begin(Node::deco().layout(row(Size::Fill, pad)));
            let (paint, wide) = words(&fits, true);
            b.leaf(Node::new("text.status.file", Role::Label).label(left.as_str()).paint(paint).size(wide, Size::Fill));
            b.end();
            if !by.is_empty() {
                b.begin(Node::deco().layout(row(Size::Fixed(author + 2.0 * pad), pad)));
                let (paint, wide) = words(by, true);
                b.leaf(Node::new("text.status.author", Role::Label).label(by.as_str()).paint(paint).size(wide, Size::Fill));
                b.end();
            }
            for (about, text) in right {
                let button = Node::new(about.id(), Role::Button).label(format!("{text}, {}", about.does())).actions(&[Does::Click]);
                b.begin(button.layout(row(Size::Hug, pad)).paint(Paint::Surface { kind: StyleKind::Row, radius: 0.0 }));
                let (paint, wide) = words(text, false);
                b.leaf(Node::deco().paint(paint).size(wide, Size::Fill));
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

    /// The pointer over it; gives what was pressed.
    pub fn input(&mut self, input: &PartInput<'_>) -> Option<About> {
        match input {
            PartInput::PointerMoved { at, .. } => {
                self.interaction.pointer_move(self.panel.tree(), *at);
            }
            PartInput::PointerDown { at, button: PointerButton::Primary, .. } => {
                self.interaction.pointer_down(self.panel.tree(), *at);
            }
            PartInput::PointerUp { at, button: PointerButton::Primary, .. } => {
                let pressed = self.interaction.pointer_up(self.panel.tree(), *at);
                self.interaction.focused = None;
                return About::ALL.into_iter().find(|about| pressed.as_deref() == Some(about.id()));
            }
            _ => {}
        }
        None
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        tree.panel(&self.panel.semantic(DESCRIBED));
    }

    /// What an assistive tool or a model asked.
    pub fn action(&self, action: &PartAction<'_>) -> Option<About> {
        let about = About::ALL.into_iter().find(|about| action.is_for(about.id()))?;
        (action.action == Action::Click).then_some(about)
    }
}
