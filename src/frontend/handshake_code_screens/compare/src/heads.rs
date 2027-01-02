//! The line above each pair when there are more of them.

use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::{PartAction, PartFrame, PartTree};
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action as Does, Align, Axis, Interaction, LayoutSpec, Node, Paint, Panel, PanelInputs, Role, Size};

const DESCRIBED: usize = 16;

/// What a press on the line does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeadAct {
    /// Shows or hides the texts.
    Toggle,
    /// Opens the file in the editor.
    Open,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HeadWords {
    pub name: String,
    pub added: usize,
    pub taken: usize,
    /// Instead of the numbers, for example why it was not read.
    pub state: String,
    pub closed: bool,
    pub opens: bool,
}

#[derive(Default)]
pub(crate) struct Head {
    /// The start of its ids.
    id: String,
    words: HeadWords,
    revision: u64,
    area: Option<Rect>,
    panel: Panel,
    interaction: Interaction,
}

impl Head {
    pub fn new(number: usize) -> Self {
        Self { id: format!("compare.head-{number}"), ..Self::default() }
    }

    fn open_id(&self) -> String {
        format!("{}.open", self.id)
    }

    /// It is out of sight.
    pub fn hide(&mut self) {
        self.area = None;
        self.interaction.hovered = None;
    }

    pub fn draw(&mut self, area: Rect, words: HeadWords, frame: &mut PartFrame<'_>) {
        if self.words != words {
            self.words = words;
            self.revision += 1;
        }
        self.area = Some(area);
        let (pad, token) = (frame.design.metric(M::SpacingS4), TextToken::Caption);
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &self.interaction,
            viewport: area,
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let (words, id, open_id) = (&self.words, self.id.as_str(), self.open_id());
        let label = |text: String, color, fill: bool| {
            let align = Align::Start;
            let paint = Paint::Label { text: text.into(), token, weight: 0, color: Some(color), align, ellipsis: fill };
            Node::deco().paint(paint).size(if fill { Size::Fill } else { Size::Hug }, Size::Fill)
        };
        let row = |w| LayoutSpec { axis: Axis::Row, w, h: Size::Fill, pad: [pad, 0.0, pad, 0.0], gap: pad, ..LayoutSpec::default() };
        let counts = format!("{} lines added, {} taken away", words.added, words.taken);
        let does = if words.closed { "show the changes" } else { "hide the changes" };
        let built = self.panel.update_with(inputs, frame.text, |b| {
            let strip = LayoutSpec { h: Size::Fixed(area.h()), pad: [0.0; 4], ..row(Size::Fixed(area.w())) };
            let strip = Node::new(&format!("{id}.line"), Role::Group).label(words.name.as_str()).layout(strip);
            b.begin(strip.paint(Paint::Fill(ColorToken::SurfaceStrip)).flags(|flags| flags.clip = true));
            let toggle = Node::new(id, Role::Button).label(format!("{}, {counts}, {does}", words.name)).actions(&[Does::Click]);
            b.begin(toggle.layout(row(Size::Fill)).paint(Paint::Surface { kind: StyleKind::Row, radius: 0.0 }));
            b.leaf(label(if words.closed { "\u{25B8}" } else { "\u{25BE}" }.to_owned(), ColorToken::TextSecondary, false));
            b.leaf(label(words.name.clone(), ColorToken::TextPrimary, true));
            if words.state.is_empty() {
                b.leaf(label(format!("+{}", words.added), ColorToken::StatusSuccess, false));
                b.leaf(label(format!("\u{2212}{}", words.taken), ColorToken::StatusError, false));
            } else {
                b.leaf(label(words.state.clone(), ColorToken::TextSecondary, false));
            }
            b.end();
            if words.opens {
                let open = Node::new(&open_id, Role::Button).label(format!("Open {}", words.name)).actions(&[Does::Click]);
                b.begin(open.layout(row(Size::Hug)).paint(Paint::Surface { kind: StyleKind::Row, radius: 0.0 }));
                b.leaf(label("Open".to_owned(), ColorToken::TextSecondary, false));
                b.end();
            }
            b.end();
        });
        debug_assert!(built.is_ok(), "{built:?}");
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
    }

    pub fn contains(&self, at: Point) -> bool {
        self.area.is_some_and(|area| area.contains(at))
    }

    /// The pointer is over it, or left it.
    pub fn hover(&mut self, at: Point) {
        if self.contains(at) {
            self.interaction.pointer_move(self.panel.tree(), at);
        } else {
            self.interaction.hovered = None;
        }
    }

    pub fn down(&mut self, at: Point) {
        self.interaction.pointer_down(self.panel.tree(), at);
    }

    pub fn up(&mut self, at: Point) -> Option<HeadAct> {
        let pressed = self.interaction.pointer_up(self.panel.tree(), at)?;
        self.interaction.focused = None;
        if *pressed == *self.id {
            return Some(HeadAct::Toggle);
        }
        (*pressed == *self.open_id()).then_some(HeadAct::Open)
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        if self.area.is_some() {
            tree.panel(&self.panel.semantic(DESCRIBED));
        }
    }

    pub fn action(&self, action: &PartAction<'_>) -> Option<HeadAct> {
        if action.action != Action::Click {
            return None;
        }
        if action.is_for(&self.id) {
            return Some(HeadAct::Toggle);
        }
        action.is_for(&self.open_id()).then_some(HeadAct::Open)
    }
}
