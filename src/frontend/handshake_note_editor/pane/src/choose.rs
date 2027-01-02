//! The small list over the text: the colours of a highlight, and the types of callouts.

use handshake_note_presentation::Rgb;
use handshake_shell_part::accessibility::accesskit::{Action, Node, Rect as Bounds, Role};
use handshake_shell_part::accessibility::SemanticNode;
use handshake_shell_part::{node_key, PartTree};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{Border, DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken};

use crate::line::rgb;

const ROW: f32 = 24.0;
const PAD: f32 = 4.0;
const WIDE: f32 = 190.0;

/// What is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Subject {
    /// The colour of the highlight at this byte.
    Colour(usize),
    /// The type of the callout at this byte.
    Type(usize),
}

pub(crate) struct Choose {
    pub subject: Subject,
    pub entries: Vec<(String, Rgb)>,
    pub chosen: usize,
    first: usize,
    shown: usize,
    rect: Rect,
}

impl Choose {
    pub fn new(subject: Subject, entries: Vec<(String, Rgb)>, chosen: usize) -> Self {
        Self { subject, entries, chosen, first: 0, shown: 0, rect: Rect::default() }
    }

    fn name(&self) -> &'static str {
        match self.subject {
            Subject::Colour(_) => "Highlight colour",
            Subject::Type(_) => "Callout type",
        }
    }

    pub fn step(&mut self, down: bool) {
        let many = self.entries.len().max(1);
        self.chosen = (self.chosen + if down { 1 } else { many - 1 }) % many;
    }

    /// Under `anchor`, or above it when there is no room, inside `area`.
    pub fn draw(&mut self, anchor: Rect, area: Rect, design: &Design, text: &mut Text, list: &mut DisplayList) {
        self.shown = (((area.h() - 2.0 * PAD) / ROW) as usize).clamp(1, self.entries.len().max(1));
        self.first = self.first.clamp((self.chosen + 1).saturating_sub(self.shown), self.chosen);
        let height = self.shown as f32 * ROW + 2.0 * PAD;
        let x = anchor.x0.min(area.x1 - WIDE).max(area.x0);
        let below = anchor.y1 + height <= area.y1 || anchor.y0 - height < area.y0;
        let y = if below { anchor.y1.min(area.y1 - height).max(area.y0) } else { anchor.y0 - height };
        self.rect = Rect::xywh(x, y, WIDE, height);
        let shadow = Rgba8 { r: 0, g: 0, b: 0, a: 90 };
        list.push(Prim::Shadow { rect: self.rect, radius: 6.0, offset_y: 4.0, blur: 12.0, color: shadow });
        let border = Some(Border { width: 1.0, color: design.color(ColorToken::EdgeControl) });
        list.push(Prim::RRect { rect: self.rect, radius: 6.0, fill: design.color(ColorToken::SurfaceRaised), border });
        let body = text.style_of(TextToken::Body, 0);
        let style = RunStyle { size: body.size, weight: body.weight, mono: body.mono, tnum: body.tnum };
        for (index, (words, colour)) in self.entries.iter().enumerate().skip(self.first).take(self.shown) {
            let row = self.row(index);
            if index == self.chosen {
                let fill = design.color(ColorToken::SurfaceRowSelected);
                list.push(Prim::RRect { rect: row, radius: 4.0, fill, border: None });
            }
            let dot = Rect::xywh(row.x0 + 7.0, row.y0 + 7.0, 10.0, 10.0);
            list.push(Prim::RRect { rect: dot, radius: 5.0, fill: rgb(*colour, 255), border: None });
            let words = text.paragraph(&ParagraphRequest::new(words, style, ROW)).unwrap_or_default();
            words.draw(list, Point::new(row.x0 + 26.0, row.y0), 0..words.lines.len(), design.color(ColorToken::TextPrimary), &[]);
        }
    }

    fn row(&self, entry: usize) -> Rect {
        let top = self.rect.y0 + PAD + (entry - self.first) as f32 * ROW;
        Rect::xywh(self.rect.x0 + PAD, top, WIDE - 2.0 * PAD, ROW)
    }

    pub fn contains(&self, at: Point) -> bool {
        self.rect.contains(at)
    }

    pub fn entry_at(&self, at: Point) -> Option<usize> {
        (self.first..self.first + self.shown).find(|entry| self.row(*entry).contains(at))
    }

    pub fn entry_of(&self, id: &str, is_for: impl Fn(&str) -> bool) -> Option<usize> {
        (0..self.entries.len()).find(|entry| is_for(&format!("{id}.{entry}")))
    }

    pub fn accessibility(&self, id: &str, tree: &mut PartTree) {
        let bounds = |rect: Rect| Bounds::new(rect.x0.into(), rect.y0.into(), rect.x1.into(), rect.y1.into());
        let mut node = Node::new(Role::ListBox);
        node.set_author_id(id.to_owned());
        node.set_label(self.name());
        node.set_bounds(bounds(self.rect));
        tree.add(None, SemanticNode::new(node_key(id), node));
        // Bounds are in the coordinates of the parent.
        let inside = |rect: Rect| bounds(rect.translate(-self.rect.x0, -self.rect.y0));
        for (index, (words, _)) in self.entries.iter().enumerate() {
            let author = format!("{id}.{index}");
            let mut node = Node::new(Role::ListBoxOption);
            node.set_author_id(author.clone());
            node.set_label(words.clone());
            node.set_selected(index == self.chosen);
            if (self.first..self.first + self.shown).contains(&index) {
                node.set_bounds(inside(self.row(index)));
            }
            node.add_action(Action::Click);
            tree.add(Some(node_key(id)), SemanticNode::new(node_key(&author), node));
        }
    }
}
