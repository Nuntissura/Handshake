//! A box with a short text in Markdown over the editor: an explanation, or more about an entry of a list.

use handshake_rich_editor_markdown::{parse_markdown, MdBlock, MdSpan};
use handshake_shell_part::accessibility::accesskit::{Node, Rect as Bounds, Role};
use handshake_shell_part::accessibility::SemanticNode;
use handshake_shell_part::{node_key, PartTree};
use kumihimo_ui::design::Design;
use kumihimo_ui::display::{Border, DisplayList, Prim};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle, Span};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, TextToken};

const PAD: f32 = 10.0;
const WIDEST: f32 = 520.0;
const HIGHEST: f32 = 300.0;
const INDENT: f32 = 18.0;

/// Where the box stands: above its place, or beside a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Above,
    Right,
}

/// The box as it was drawn last.
#[derive(Default)]
pub(crate) struct MarkdownBox {
    source: String,
    blocks: Vec<MdBlock>,
    rect: Rect,
    /// How far its text is scrolled, and how far it can be.
    scrolled: f32,
    furthest: f32,
}

/// Lays the blocks out one under the other.
struct Writer<'a> {
    design: &'a Design,
    text: &'a mut Text,
    list: DisplayList,
    body: RunStyle,
    x: f32,
    y: f32,
    right: f32,
    widest: f32,
}

impl Writer<'_> {
    fn words(&mut self, words: &str, spans: &[Span], style: RunStyle, colors: &[(std::ops::Range<usize>, Rgba8)]) {
        let height = (style.size * 1.45).round();
        let wrap_width = Some((self.right - self.x).max(40.0));
        let request = ParagraphRequest { spans, wrap_width, ..ParagraphRequest::new(words, style, height) };
        let Ok(paragraph) = self.text.paragraph(&request) else { return };
        let color = self.design.color(ColorToken::TextPrimary);
        paragraph.draw(&mut self.list, Point::new(self.x, self.y), 0..paragraph.lines.len(), color, colors);
        self.widest = self.widest.max(self.x + paragraph.width);
        self.y += paragraph.height;
    }

    fn spans(&mut self, spans: &[MdSpan], style: RunStyle) {
        let (mut words, mut styles, mut colors) = (String::new(), Vec::new(), Vec::new());
        for span in spans {
            let from = words.len();
            words.push_str(&span.text);
            let weight = if span.bold { 700 } else { style.weight };
            styles.push(Span { range: from..words.len(), style: RunStyle { weight, mono: span.code || style.mono, ..style } });
            let token = match span {
                MdSpan { link: Some(_), .. } => ColorToken::AccentBase,
                MdSpan { strikethrough: true, .. } | MdSpan { italic: true, .. } => ColorToken::TextSecondary,
                _ => continue,
            };
            colors.push((from..words.len(), self.design.color(token)));
        }
        styles.retain(|span| !span.range.is_empty());
        colors.retain(|(range, _)| !range.is_empty());
        self.words(&words, &styles, style, &colors);
    }

    fn items(&mut self, items: &[Vec<MdBlock>], sign: impl Fn(usize) -> String) {
        for (index, item) in items.iter().enumerate() {
            let top = self.y;
            self.words(&sign(index), &[], self.body, &[]);
            self.y = top;
            self.x += INDENT;
            self.blocks(item, 2.0);
            self.x -= INDENT;
        }
    }

    fn blocks(&mut self, blocks: &[MdBlock], gap: f32) {
        for (index, block) in blocks.iter().enumerate() {
            if index > 0 {
                self.y += gap;
            }
            match block {
                MdBlock::Heading { spans, .. } => self.spans(spans, RunStyle { weight: 700, ..self.body }),
                MdBlock::Paragraph { spans } => self.spans(spans, self.body),
                MdBlock::BulletList { items } => self.items(items, |_| "\u{2022}".to_owned()),
                MdBlock::OrderedList { start, items } => self.items(items, |index| format!("{}.", start + index as u64)),
                MdBlock::Quote { children } => {
                    let top = self.y;
                    self.x += INDENT / 2.0;
                    self.blocks(children, gap);
                    self.x -= INDENT / 2.0;
                    let color = self.design.color(ColorToken::EdgeControl);
                    self.list.push(Prim::Rect { rect: Rect::new(self.x, top, self.x + 2.0, self.y), color });
                }
                MdBlock::CodeBlock { code, .. } => self.words(code.trim_end(), &[], RunStyle { mono: true, ..self.body }, &[]),
                MdBlock::Table { headers, rows } => {
                    let line = |cells: &[Vec<MdSpan>], bold: bool| {
                        let mut all = Vec::new();
                        for cell in cells {
                            if !all.is_empty() {
                                all.push(MdSpan::text("  \u{2502}  "));
                            }
                            all.extend(cell.iter().cloned().map(|span| MdSpan { bold: span.bold || bold, ..span }));
                        }
                        all
                    };
                    self.spans(&line(headers, true), self.body);
                    for row in rows {
                        self.spans(&line(row, false), self.body);
                    }
                }
                MdBlock::Rule => {
                    let rect = Rect::xywh(self.x, self.y + 2.0, self.right - self.x, 1.0);
                    self.list.push(Prim::Rect { rect, color: self.design.color(ColorToken::EdgeSubtle) });
                    self.y += 5.0;
                }
            }
        }
    }
}

impl MarkdownBox {
    /// Draws `source` beside `anchor`, inside `area`. An empty text closes the box.
    pub fn draw(
        &mut self,
        source: &str,
        (anchor, side): (Rect, Side),
        area: Rect,
        (design, text, list): (&Design, &mut Text, &mut DisplayList),
    ) {
        if source != self.source {
            self.scrolled = 0.0;
            self.blocks = parse_markdown(source);
            source.clone_into(&mut self.source);
        }
        let most = match side {
            Side::Above => area.w(),
            Side::Right => (area.x1 - anchor.x1).max(anchor.x0 - area.x0) - 4.0,
        };
        if self.blocks.is_empty() || most < 120.0 {
            return self.close();
        }
        let body = text.style_of(TextToken::Body, 0);
        let body = RunStyle { size: body.size, weight: body.weight, mono: false, tnum: false };
        let right = most.min(WIDEST) - 2.0 * PAD;
        let mut writer = Writer { design, text, list: DisplayList::default(), body, x: 0.0, y: 0.0, right, widest: 0.0 };
        writer.blocks(&self.blocks, 6.0);
        let (inner, high, widest) = (writer.list, writer.y, writer.widest);
        let width = widest.min(right) + 2.0 * PAD;
        let room = match side {
            Side::Above => (anchor.y0 - area.y0).max(area.y1 - anchor.y1),
            Side::Right => area.h(),
        };
        let height = (high + 2.0 * PAD).min(HIGHEST).min(room.max(40.0));
        self.furthest = (high + 2.0 * PAD - height).max(0.0);
        self.scrolled = self.scrolled.clamp(0.0, self.furthest);
        let (x, y) = match side {
            Side::Above if anchor.y0 - height >= area.y0 => (anchor.x0, anchor.y0 - height),
            Side::Above => (anchor.x0, anchor.y1),
            Side::Right if anchor.x1 + 4.0 + width <= area.x1 => (anchor.x1 + 4.0, anchor.y0),
            Side::Right => (anchor.x0 - 4.0 - width, anchor.y0),
        };
        let (x, y) = (x.min(area.x1 - width).max(area.x0), y.min(area.y1 - height).max(area.y0));
        self.rect = Rect::xywh(x, y, width, height);

        let shadow = Rgba8 { r: 0, g: 0, b: 0, a: 90 };
        list.push(Prim::Shadow { rect: self.rect, radius: 6.0, offset_y: 4.0, blur: 12.0, color: shadow });
        let border = Some(Border { width: 1.0, color: design.color(ColorToken::EdgeControl) });
        list.push(Prim::RRect { rect: self.rect, radius: 6.0, fill: design.color(ColorToken::SurfaceRaised), border });
        list.push(Prim::PushScissor(self.rect.inset(1.0, 1.0, 1.0, 1.0)));
        list.items.extend(inner.items.iter().map(|item| item.translated(x + PAD, y + PAD - self.scrolled)));
        list.push(Prim::PopScissor);
    }

    pub fn close(&mut self) {
        *self = Self::default();
    }

    pub fn contains(&self, at: Point) -> bool {
        self.rect.contains(at)
    }

    pub fn scroll(&mut self, by: f32) {
        self.scrolled = (self.scrolled + by).clamp(0.0, self.furthest);
    }

    pub fn accessibility(&self, id: &str, tree: &mut PartTree) {
        if self.source.is_empty() {
            return;
        }
        let mut node = Node::new(Role::Tooltip);
        node.set_author_id(id.to_owned());
        node.set_label(self.source.clone());
        let rect = self.rect;
        node.set_bounds(Bounds::new(rect.x0.into(), rect.y0.into(), rect.x1.into(), rect.y1.into()));
        tree.add(None, SemanticNode::new(node_key(id), node));
    }
}
