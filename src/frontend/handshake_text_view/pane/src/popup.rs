//! A list over the text: suggestions under the caret, and the menu of the right button.

use handshake_shell_part::accessibility::accesskit::{Action, Node, Rect as Bounds, Role};
use handshake_shell_part::accessibility::SemanticNode;
use handshake_shell_part::{node_key, PartTree};
use handshake_text_view_session::{HighlightScope, Icon, ListEntry};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{Border, DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken};

use crate::colors::code_color;

const ROW: f32 = 24.0;
const PAD: f32 = 4.0;
const SIDE: f32 = 10.0;
const MOST: usize = 12;
/// The room for the sign before an entry, when one has it.
const SIGN: f32 = 20.0;
const WIDEST: f32 = 480.0;

/// A list over the text, as it was drawn last: for the pointer and for assistive tools.
#[derive(Default)]
pub struct Popup {
    rect: Rect,
    /// The entry at the top; the list follows the chosen one.
    first: usize,
    entries: Vec<ListEntry>,
    chosen: Option<usize>,
}

impl Popup {
    /// Draws the list under `anchor`, or above it when there is no room, inside `area`.
    pub fn draw(
        &mut self,
        entries: Vec<ListEntry>,
        chosen: Option<usize>,
        anchor: Rect,
        area: Rect,
        (design, text, list): (&Design, &mut Text, &mut DisplayList),
    ) {
        (self.entries, self.chosen) = (entries, chosen);
        let room = (((area.h() - 2.0 * PAD) / ROW) as usize).clamp(1, MOST);
        let many = self.entries.len().min(room);
        if many == 0 {
            return self.close();
        }
        let chosen = self.chosen.unwrap_or(0).min(self.entries.len() - 1);
        self.first = self.first.clamp((chosen + 1).saturating_sub(many), chosen).min(self.entries.len() - many);
        let body = text.style_of(TextToken::Body, 0);
        let style = RunStyle { size: body.size, weight: body.weight, mono: false, tnum: false };
        let lines: Vec<_> = self.entries[self.first..self.first + many]
            .iter()
            .map(|entry| {
                let mut line = |words: &str| text.paragraph(&ParagraphRequest::new(words, style, ROW)).unwrap_or_default();
                (line(&entry.text), line(&entry.detail))
            })
            .collect();
        let sign = if self.entries.iter().any(|entry| entry.icon.is_some()) { SIGN } else { 0.0 };
        let gap = |detail: f32| if detail > 0.0 { detail + 2.0 * SIDE } else { 0.0 };
        let widest = lines.iter().map(|(words, detail)| words.width + gap(detail.width)).fold(120.0, f32::max);
        let (width, height) = ((widest + sign + 2.0 * SIDE).min(WIDEST).min(area.w()), many as f32 * ROW + 2.0 * PAD);
        let x = anchor.x0.min(area.x1 - width).max(area.x0);
        let below = anchor.y1 + height <= area.y1 || anchor.y0 - height < area.y0;
        let y = if below { anchor.y1.min(area.y1 - height).max(area.y0) } else { anchor.y0 - height };
        self.rect = Rect::xywh(x, y, width, height);

        let shadow = Rgba8 { r: 0, g: 0, b: 0, a: 90 };
        list.push(Prim::Shadow { rect: self.rect, radius: 6.0, offset_y: 4.0, blur: 12.0, color: shadow });
        let border = Some(Border { width: 1.0, color: design.color(ColorToken::EdgeControl) });
        let fill = design.color(ColorToken::SurfaceRaised);
        list.push(Prim::RRect { rect: self.rect, radius: 6.0, fill, border });
        list.push(Prim::PushScissor(self.rect));
        for (index, (words, detail)) in lines.iter().enumerate() {
            let row = self.row(self.first + index);
            if self.chosen == Some(self.first + index) {
                let fill = design.color(ColorToken::SurfaceRowSelected);
                list.push(Prim::RRect { rect: row, radius: 4.0, fill, border: None });
            }
            let entry = &self.entries[self.first + index];
            let left = row.x0 + SIDE - PAD + sign;
            if let Some((sign, scope)) = entry.icon.map(sign_of) {
                let style = RunStyle { mono: true, ..style };
                let sign = text.paragraph(&ParagraphRequest::new(sign, style, ROW)).unwrap_or_default();
                let color = scope.map_or(design.color(ColorToken::TextSecondary), |scope| code_color(design, scope));
                let x = left - SIGN + (SIGN - 6.0 - sign.width) / 2.0;
                sign.draw(list, Point::new(x, row.y0), 0..sign.lines.len(), color, &[]);
            }
            let color = design.color(if entry.old { ColorToken::TextTertiary } else { ColorToken::TextPrimary });
            words.draw(list, Point::new(left, row.y0), 0..words.lines.len(), color, &[]);
            if entry.old {
                let rect = Rect::xywh(left, row.y0 + ROW / 2.0, words.width, 1.0);
                list.push(Prim::Rect { rect, color });
            }
            let color = design.color(ColorToken::TextTertiary);
            let x = (row.x1 - SIDE + PAD - detail.width).max(left + words.width + SIDE);
            detail.draw(list, Point::new(x, row.y0), 0..detail.lines.len(), color, &[]);
        }
        list.push(Prim::PopScissor);
    }

    fn row(&self, entry: usize) -> Rect {
        let top = self.rect.y0 + PAD + (entry - self.first) as f32 * ROW;
        Rect::xywh(self.rect.x0 + PAD, top, self.rect.w() - 2.0 * PAD, ROW)
    }

    /// Where it was drawn.
    pub fn rect(&self) -> Rect {
        self.rect
    }

    pub fn close(&mut self) {
        *self = Self::default();
    }

    pub fn contains(&self, at: Point) -> bool {
        self.rect.contains(at)
    }

    pub fn entry_at(&self, at: Point) -> Option<usize> {
        let many = ((self.rect.h() - 2.0 * PAD) / ROW).round().max(0.0) as usize;
        let shown = self.first..(self.first + many).min(self.entries.len());
        self.contains(at).then(|| shown.into_iter().find(|entry| self.row(*entry).contains(at)))?
    }

    fn entry_id(id: &str, entry: usize) -> String {
        format!("{id}.{entry}")
    }

    /// The entry whose node an action is for. `id` is that of the list, as in [`Self::accessibility`].
    pub fn entry_of(&self, id: &str, is_for: impl Fn(&str) -> bool) -> Option<usize> {
        (0..self.entries.len()).find(|entry| is_for(&Self::entry_id(id, *entry)))
    }

    pub fn accessibility(&self, id: &str, label: &str, tree: &mut PartTree) {
        if self.entries.is_empty() {
            return;
        }
        let bounds = |rect: Rect| Bounds::new(rect.x0.into(), rect.y0.into(), rect.x1.into(), rect.y1.into());
        let mut node = Node::new(Role::ListBox);
        node.set_author_id(id.to_owned());
        node.set_label(label.to_owned());
        node.set_bounds(bounds(self.rect));
        tree.add(None, SemanticNode::new(node_key(id), node));
        for (index, entry) in self.entries.iter().enumerate() {
            let author = Self::entry_id(id, index);
            let mut node = Node::new(Role::ListBoxOption);
            node.set_author_id(author.clone());
            node.set_label(entry.text.clone());
            node.set_description(entry.detail.clone());
            node.set_selected(self.chosen == Some(index));
            if index >= self.first && index < self.first + MOST {
                node.set_bounds(bounds(self.row(index)));
            }
            node.add_action(Action::Click);
            tree.add(Some(node_key(id)), SemanticNode::new(node_key(&author), node));
        }
    }
}

/// The sign before an entry, and the colour that it has in code.
fn sign_of(icon: Icon) -> (&'static str, Option<HighlightScope>) {
    match icon {
        Icon::Text => ("a", None),
        Icon::Function => ("\u{192}", Some(HighlightScope::Function)),
        Icon::Field => ("\u{25ab}", Some(HighlightScope::Keyword)),
        Icon::Variable => ("x", Some(HighlightScope::Keyword)),
        Icon::Constant => ("\u{3c0}", Some(HighlightScope::Number)),
        Icon::Class => ("C", Some(HighlightScope::Type)),
        Icon::Interface => ("I", Some(HighlightScope::Type)),
        Icon::Struct => ("S", Some(HighlightScope::Type)),
        Icon::Enum => ("E", Some(HighlightScope::Type)),
        Icon::Module => ("M", None),
        Icon::Keyword => ("K", Some(HighlightScope::Keyword)),
        Icon::Snippet => ("\u{2026}", None),
        Icon::Colour => ("#", Some(HighlightScope::String)),
        Icon::File => ("F", None),
        Icon::Folder => ("/", None),
        Icon::Fix => ("+", Some(HighlightScope::Number)),
        Icon::Other => ("\u{b7}", None),
    }
}
