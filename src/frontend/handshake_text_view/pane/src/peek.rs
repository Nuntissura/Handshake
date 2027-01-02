//! The small editor between two lines: a definition or a use in this file or in another one.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use handshake_shell_part::accessibility::accesskit::{Action, Node, Rect as Bounds, Role};
use handshake_shell_part::accessibility::SemanticNode;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{node_key, CursorShape, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree};
use handshake_text_look::Options;
use handshake_text_view_session::Peek;
use kumihimo_ui::display::Prim;
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::tokens::{ColorToken, TextToken};

use crate::inset::Inset;
use crate::pane::TextPane;

const TITLE: f32 = 26.0;
const SIDE: f32 = 10.0;
const CLOSE: &str = "peek.close";

struct PeekPart {
    title: String,
    rows: usize,
    pane: TextPane,
    close: Rect,
    closed: Rc<Cell<bool>>,
}

/// Whether both are the same place.
pub(crate) fn is_same(one: &Peek, other: &Peek) -> bool {
    Arc::ptr_eq(&one.document, &other.document)
        && (one.line, one.rows, &one.at, &one.title) == (other.line, other.rows, &other.at, &other.title)
}

/// `closed` becomes true when the person closes it.
pub(crate) fn inset(peek: &Peek, options: &Options, mark: Rgba8, closed: Rc<Cell<bool>>) -> Inset {
    let mut pane = TextPane::new("peek.field", &peek.title, Arc::clone(&peek.document));
    pane.set_options(options);
    let (text, _) = peek.document.text();
    let line = text.byte_to_line(peek.at.start).unwrap_or(0);
    let column = peek.at.start - text.line_to_byte(line).unwrap_or(peek.at.start).min(peek.at.start);
    let letters = text.byte_slice_to_string(peek.at.start - column..peek.at.start).chars().count();
    pane.view().go_to(line, letters);
    pane.set_fills(vec![(peek.at.clone(), mark)]);
    let part = PeekPart { title: peek.title.clone(), rows: peek.rows.max(1), pane, close: Rect::default(), closed };
    Inset { line: peek.line, part: Box::new(part) }
}

impl Part for PeekPart {
    fn id(&self) -> &'static str {
        "peek"
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    fn height(&self) -> f32 {
        TITLE + self.rows as f32 * self.pane.line_height() + 1.0
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        let (area, design) = (frame.area(), frame.design);
        frame.list.push(Prim::Rect { rect: area, color: design.color(ColorToken::SurfacePanel) });
        let head = Rect::xywh(0.0, 0.0, area.w(), TITLE);
        frame.list.push(Prim::Rect { rect: head, color: design.color(ColorToken::SurfaceRaised) });
        let body = frame.text.style_of(TextToken::Body, 0);
        let style = RunStyle { size: body.size, weight: 600, mono: false, tnum: false };
        if let Ok(title) = frame.text.paragraph(&ParagraphRequest::new(&self.title, style, TITLE)) {
            title.draw(frame.list, Point::new(SIDE, 0.0), 0..1, design.color(ColorToken::TextPrimary), &[]);
        }
        self.close = Rect::new(area.x1 - TITLE, 0.0, area.x1, TITLE);
        let (middle, color) = (Point::new(area.x1 - TITLE / 2.0, TITLE / 2.0), design.color(ColorToken::TextSecondary));
        for down in [-4.0, 4.0] {
            let (a, b) = (Point::new(middle.x - 4.0, middle.y - down), Point::new(middle.x + 4.0, middle.y + down));
            frame.list.push(Prim::Line { a, b, width: 1.5, color });
        }
        self.pane.draw(Rect::new(0.0, TITLE, area.x1, area.y1 - 1.0), frame);
        for y in [0.0, area.y1 - 1.0] {
            let rect = Rect::xywh(0.0, y, area.w(), 1.0);
            frame.list.push(Prim::Rect { rect, color: design.color(ColorToken::AccentBase) });
        }
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        match input {
            PartInput::PointerDown { at, .. } if self.close.contains(*at) => self.closed.set(true),
            PartInput::PointerMoved { at, .. } if self.close.contains(*at) => context.cursor(CursorShape::Arrow),
            _ => _ = self.pane.input(input, context),
        }
    }

    fn text_focus(&self) -> Option<PartText> {
        self.pane.text_focus()
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.pane.accessibility(tree);
        let mut node = Node::new(Role::Button);
        node.set_author_id(CLOSE.to_owned());
        node.set_label("Close".to_owned());
        let rect = self.close;
        node.set_bounds(Bounds::new(rect.x0.into(), rect.y0.into(), rect.x1.into(), rect.y1.into()));
        node.add_action(Action::Click);
        tree.add(None, SemanticNode::new(node_key(CLOSE), node));
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        if action.is_for(CLOSE) {
            self.closed.set(true);
        } else {
            self.pane.action(action, context);
        }
    }

    fn key_context(&self) -> Context {
        self.pane.key_context()
    }

    fn run(&mut self, command: &'static Command, _: Option<&serde_json::Value>, context: &mut PartContext<'_>) -> bool {
        self.pane.run(command.name, context).is_some()
    }
}
