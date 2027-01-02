//! What stands around the terminals: the tabs with their buttons, lines under a pane, the command whose output is in
//! view, suggestions. Only names go to the accessibility tree.

use std::sync::Arc;

use handshake_terminal_panel::TerminalId;
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::display::{DisplayList, Prim, Side};
use kumihimo_ui::geom::{Point, Rect, Rgba8};
use kumihimo_ui::icons;
use kumihimo_ui::display::IconId;
use kumihimo_ui::paragraph::{ParagraphRequest, RunStyle};
use kumihimo_ui::text::Text;
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action, Align, Axis, Builder, LayoutSpec, Node, Paint, Role, Size};
use kumihimo_ui::widgets::{button, ghost_icon_button};

/// Width of one button of the bar.
const BUTTON: f32 = 28.0;
/// Id, name and icon of the buttons at the right of the bar.
const BUTTONS: [(&str, &str, &str); 6] = [
    ("terminal.new", "New terminal", "plus"),
    ("terminal.shells", "New terminal with another shell", "chev_down"),
    ("terminal.split", "Split the terminal", "split"),
    ("terminal.find", "Find in the terminal", "find"),
    ("terminal.list", "All terminals", "menu"),
    ("terminal.menu", "More", "more"),
];
/// Around the words that stand there instead of a terminal.
pub(crate) const EMPTY_PAD: f32 = 24.0;
/// Left and right in a line under a terminal.
pub(crate) const STRIP_PAD: f32 = 12.0;
pub(crate) const OFFER_ROW: f32 = 22.0;
pub(crate) const OFFER_WIDTH: f32 = 420.0;

pub(crate) struct Tab {
    /// The pane in front.
    pub terminal: TerminalId,
    pub name: String,
    pub icon: Option<IconId>,
    /// Stands there when there is no icon.
    pub letters: &'static str,
    pub color: Rgba8,
    pub active: bool,
    /// A command runs, or a program rang.
    pub dot: Option<ColorToken>,
    pub state: &'static str,
}

/// A line under the lines of a pane.
pub(crate) struct Strip {
    pub area: Rect,
    pub terminal: TerminalId,
    pub text: Lines,
    /// Id without its number, and label.
    pub button: Option<(&'static str, &'static str)>,
}

pub(crate) struct Pane {
    pub area: Rect,
    pub terminal: TerminalId,
    pub name: String,
    /// The command whose output is in view while its own line is not.
    pub above: Option<(Rect, String)>,
}

pub(crate) struct Offer {
    pub area: Rect,
    pub rows: Vec<(String, &'static str)>,
    pub at: usize,
}

/// Words on as many lines as they need.
pub(crate) struct Lines {
    pub text: String,
    drawn: Arc<DisplayList>,
    width: f32,
    pub height: f32,
}

impl Lines {
    pub fn new(words: String, width: f32, color: ColorToken, text: &mut Text, design: &Design) -> Self {
        let found = text.style_of(TextToken::Body, 0);
        let style = RunStyle { size: found.size, weight: found.weight, mono: found.mono, tnum: found.tnum };
        let width = width.max(1.0);
        let request = ParagraphRequest { wrap_width: Some(width), ..ParagraphRequest::new(&words, style, found.line) };
        let mut list = DisplayList::default();
        // `Text` keeps the reason when it refuses; a screen reader still gets the words.
        let height = text.paragraph(&request).map_or(found.line, |paragraph| {
            paragraph.draw(&mut list, Point::new(0.0, 0.0), 0..paragraph.lines.len(), design.color(color), &[]);
            paragraph.height
        });
        Self { text: words, drawn: Arc::new(list), width, height }
    }

    fn node(&self) -> Node {
        let size = (Size::Fixed(self.width), Size::Fixed(self.height));
        Node::deco().paint(Paint::Drawn(self.drawn.clone())).size(size.0, size.1)
    }
}

/// How wide a button with this name is.
pub(crate) fn button_width(name: &str, text: &mut Text, design: &Design) -> f32 {
    let width = text.measure(name, TextToken::Body, 0).ceil() + 2.0 * design.metric(M::SizeTabPadX);
    width.max(design.metric(M::SizeButtonMinW))
}

/// Everything that is drawn around the terminals at one moment.
pub(crate) struct Chrome {
    pub bar: Rect,
    pub tabs: Vec<Tab>,
    pub panes: Vec<Pane>,
    pub strips: Vec<Strip>,
    pub offer: Option<Offer>,
    /// Instead of a terminal: the words, and whether there is a button to open one.
    pub empty: Option<(Lines, bool)>,
    pub said: Option<(Rect, Lines)>,
    /// The title of a sheet that does not describe itself.
    pub sheet: Option<String>,
}

fn label(text: &str, token: TextToken, color: Option<ColorToken>, width: Size) -> Node {
    let paint = Paint::Label { text: text.to_owned(), token, weight: 0, color, align: Align::Start, ellipsis: true };
    Node::deco().paint(paint).size(width, Size::Fill)
}

fn row(pad: f32, gap: f32) -> LayoutSpec {
    LayoutSpec { axis: Axis::Row, gap, pad: [pad, 0.0, pad, 0.0], cross: Align::Center, ..LayoutSpec::default() }
}

fn placed(node: Node, area: Rect, pad: f32) -> Node {
    node.layout(row(pad, 8.0)).at(area)
}

/// The tabs that fit beside the buttons, with the one in front among them, and the width of each.
fn tabs_in_view(count: usize, active: usize, room: f32, (least, most): (f32, f32)) -> (std::ops::Range<usize>, f32) {
    let width = (room / count.max(1) as f32).clamp(least, most);
    let fit = ((room / width) as usize).max(1);
    let first = if count <= fit { 0 } else { active.saturating_sub(fit / 2).min(count - fit) };
    (first..(first + fit).min(count), width)
}

fn tab(b: &mut Builder<'_>, tab: &Tab, area: Rect) {
    let TerminalId(number) = tab.terminal;
    let node = Node::new(format!("terminal.tab-{number}"), Role::Tab)
        .label(tab.name.as_str())
        .value(tab.state)
        .actions(&[Action::Click])
        .flags(|flags| flags.selected = tab.active)
        .seam(Side::Right)
        .paint(Paint::Surface { kind: StyleKind::Tab, radius: 0.0 });
    b.begin(placed(node, area, 8.0));
    let mut mark = DisplayList::default();
    mark.push(Prim::RRect { rect: Rect::xywh(0.0, 0.0, 3.0, 14.0), radius: 1.5, fill: tab.color, border: None });
    b.leaf(Node::deco().paint(Paint::Drawn(Arc::new(mark))).size(Size::Fixed(3.0), Size::Fixed(14.0)));
    match tab.icon {
        Some(icon) => {
            let size = Size::Fixed(14.0);
            b.leaf(Node::deco().paint(Paint::Icon { icon, size: 14.0 }).size(size, size));
        }
        None => {
            b.leaf(label(tab.letters, TextToken::Mono, Some(ColorToken::TextSecondary), Size::Hug));
        }
    }
    b.leaf(label(&tab.name, TextToken::Tab, None, Size::Fill));
    if let Some(color) = tab.dot {
        let round = Paint::Round { fill: Some(color), radius: 3.0, border: None };
        b.leaf(Node::deco().paint(round).size(Size::Fixed(6.0), Size::Fixed(6.0)));
    }
    if let Some(icon) = icons::ui("close") {
        ghost_icon_button(b, &format!("terminal.close-{number}"), "Close the terminal", icon, 20.0, 20.0, 12.0, None);
    }
    b.end();
}

/// Builds it in a panel over the whole area of the part.
pub(crate) fn build(b: &mut Builder<'_>, chrome: &Chrome) {
    let d = b.design();
    let bar = Node::new("terminal.bar", Role::Toolbar).label("Terminals").paint(Paint::Fill(ColorToken::SurfaceStrip));
    b.begin(bar.seam(Side::Bottom).at(chrome.bar));
    let buttons = chrome.bar.w() - BUTTON * BUTTONS.len() as f32;
    let widths = (d.metric(M::SizeTabDocumentMinW), d.metric(M::SizeTabDocumentMaxW));
    let active = chrome.tabs.iter().position(|tab| tab.active).unwrap_or(0);
    let (shown, width) = tabs_in_view(chrome.tabs.len(), active, buttons, widths);
    b.begin(Node::new("terminal.tabs", Role::TabList).label("Open terminals").at(Rect::xywh(0.0, 0.0, buttons.max(0.0), chrome.bar.h())).flags(|flags| flags.clip = true));
    for (place, at) in shown.enumerate() {
        tab(b, &chrome.tabs[at], Rect::xywh(place as f32 * width, 0.0, width, chrome.bar.h()));
    }
    b.end();
    for (place, (id, name, icon)) in BUTTONS.iter().enumerate() {
        if let Some(icon) = icons::ui(icon) {
            b.begin(Node::deco().at(Rect::xywh(buttons + place as f32 * BUTTON, 3.0, BUTTON, chrome.bar.h() - 6.0)));
            ghost_icon_button(b, id, name, icon, BUTTON, chrome.bar.h() - 6.0, 14.0, None);
            b.end();
        }
    }
    b.end();
    for (place, pane) in chrome.panes.iter().enumerate() {
        let TerminalId(number) = pane.terminal;
        let node = Node::new(format!("terminal.pane-{number}"), Role::MultilineTextInput);
        let node = node.label(pane.name.as_str()).actions(&[Action::Focus]);
        b.leaf(if place > 0 { node.seam(Side::Left) } else { node }.at(pane.area));
        if let Some((area, command)) = &pane.above {
            let node = Node::new(format!("terminal.above-{number}"), Role::Button)
                .label("The command of this output")
                .actions(&[Action::Click])
                .seam(Side::Bottom)
                .paint(Paint::Fill(ColorToken::SurfaceRaised));
            b.begin(placed(node, *area, 16.0));
            b.leaf(label(command, TextToken::Mono, Some(ColorToken::TextPrimary), Size::Fill));
            b.end();
        }
    }
    for strip in &chrome.strips {
        let TerminalId(number) = strip.terminal;
        let node = Node::new(format!("terminal.state-{number}"), Role::Status).label(strip.text.text.as_str());
        b.begin(placed(node.paint(Paint::Fill(ColorToken::SurfaceStrip)), strip.area, STRIP_PAD));
        b.leaf(strip.text.node());
        if let Some((id, name)) = strip.button {
            button(b, &format!("terminal.{id}-{number}"), name, true);
        }
        b.end();
    }
    if let Some((words, opens)) = &chrome.empty {
        let area = Rect::xywh(EMPTY_PAD, chrome.bar.y1 + EMPTY_PAD, words.width, words.height);
        b.begin(placed(Node::new("terminal.empty", Role::Status).label(words.text.as_str()), area, 0.0));
        b.leaf(words.node());
        b.end();
        if *opens {
            b.begin(placed(Node::deco(), Rect::xywh(area.x0, area.y1 + 8.0, area.w(), 28.0), 0.0));
            button(b, "terminal.first", "New terminal", true);
            b.end();
        }
    }
    if let Some((area, words)) = &chrome.said {
        let node = Node::new("terminal.message", Role::Status).label(words.text.as_str());
        b.begin(placed(node.paint(Paint::Fill(ColorToken::StatusErrorBg)), *area, STRIP_PAD));
        b.leaf(words.node());
        b.end();
    }
    if let Some(offer) = &chrome.offer {
        let paint = Paint::Round { fill: Some(ColorToken::SurfaceRaised), radius: 3.0, border: Some(ColorToken::EdgeControl) };
        b.begin(Node::new("terminal.suggestions", Role::Menu).label("Suggestions").paint(paint).at(offer.area));
        for (at, (text, kind)) in offer.rows.iter().enumerate() {
            let area = Rect::xywh(0.0, at as f32 * OFFER_ROW, offer.area.w(), OFFER_ROW);
            let node = Node::new(format!("terminal.suggestion-{at}"), Role::MenuItem)
                .label(*kind)
                .actions(&[Action::Click])
                .flags(|flags| flags.selected = at == offer.at)
                .paint(Paint::Surface { kind: StyleKind::Row, radius: 0.0 });
            b.begin(placed(node, area, 8.0));
            b.leaf(label(text, TextToken::Mono, Some(ColorToken::TextPrimary), Size::Fill));
            b.leaf(label(kind, TextToken::Caption, Some(ColorToken::TextSecondary), Size::Hug));
            b.end();
        }
        b.end();
    }
    if let Some(title) = &chrome.sheet {
        b.leaf(Node::new("terminal.dialog", Role::Region).label(title.as_str()).at(Rect::xywh(0.0, chrome.bar.y1, 1.0, 1.0)));
    }
}
