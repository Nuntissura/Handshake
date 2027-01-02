//! A tab for each open file, above the text. Tabs that do not fit are reached with the wheel and the two arrows.

use std::ops::Range;
use std::time::{Duration, Instant};

use handshake_code_documents::{FileId, FileInfo};
use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::{PartAction, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::display::IconId;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::icons;
use kumihimo_ui::text::MAX_LABEL_BYTES;
use kumihimo_ui::tokens::{ColorToken, StyleKind, TextToken};
use kumihimo_ui::tree::{Action as Offers, Align, Axis, Builder, Interaction, LayoutSpec, Node, Paint, Panel, PanelInputs, Role, Size};
use kumihimo_ui::widgets::{document_tab, ghost_icon_button};

/// The widest a name is drawn; a longer one is shortened in the middle.
const WIDEST_NAME: f32 = 200.0;
const ARROW: f32 = 24.0;
/// How many nodes assistive tools are given.
const DESCRIBED: usize = 2048;
/// How far a pressed tab is moved before it is dragged.
const DRAG: f32 = 6.0;
const ACTIVE_WEIGHT: u16 = 600;
/// So long the pointer rests on a tab before its whole name shows.
const REST: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabAct {
    Show(FileId),
    Close(FileId),
    /// Pin it, or let it go again.
    Pin(FileId),
    /// It is no preview any more.
    Keep(FileId),
}

#[derive(Clone, PartialEq)]
struct Tab {
    id: FileId,
    /// With the folder, when two open files have the same name.
    name: String,
    unsaved: bool,
    pinned: bool,
    preview: bool,
}

#[derive(Default)]
pub(crate) struct Tabs {
    tabs: Vec<Tab>,
    front: Option<FileId>,
    first: usize,
    /// The front was not yet brought into view.
    reveal: bool,
    revision: u64,
    area: Rect,
    panel: Panel,
    interaction: Interaction,
    /// The middle button went down on this tab.
    middle: Option<FileId>,
    /// The first button went down here on this tab.
    pressed: Option<(FileId, Point)>,
    dragged: Option<FileId>,
    /// The left edges of the tabs from `first` on, and the right one of the last that is seen.
    edges: Vec<f32>,
    /// The names as they are drawn.
    names: Vec<String>,
    /// The tab under the pointer, and since when.
    over: Option<(FileId, Instant)>,
    tip: Panel,
    tip_is_shown: bool,
}

fn author(id: FileId) -> String {
    format!("text.tab-{}", id.number())
}

/// The names as they are told apart.
fn named(files: &[FileInfo], pinned: &[FileId], preview: Option<FileId>) -> Vec<Tab> {
    let twice = |file: &FileInfo| files.iter().any(|other| other.id != file.id && other.name == file.name);
    let folder = |file: &FileInfo| Some(file.path.as_ref()?.parent()?.file_name()?.to_string_lossy().into_owned());
    files
        .iter()
        .map(|file| {
            let name = match folder(file).filter(|_| twice(file)) {
                Some(folder) => format!("{} ({folder})", file.name),
                None => file.name.clone(),
            };
            Tab { id: file.id, name, unsaved: file.unsaved, pinned: pinned.contains(&file.id), preview: preview == Some(file.id) }
        })
        .collect()
}

/// As [`document_tab`], for a tab with a pin where that has the button that closes, and for one that is only a preview.
fn other_tab(b: &mut Builder<'_>, tab: &Tab, shown: &str, wide: f32, active: bool) {
    let own = author(tab.id);
    let design = b.design();
    let [gap, left, right, button, dot, icon] = [
        M::SpacingS3,
        M::ComponentDocTabPadL,
        M::ComponentDocTabPadR,
        M::ComponentDocTabClose,
        M::ComponentDocTabDot,
        M::ComponentIconMicro,
    ]
    .map(|token| design.metric(token));
    let radius = design.metric(M::RadiusR0Docked);
    let name = if tab.name.len() <= MAX_LABEL_BYTES { tab.name.as_str() } else { shown };
    let name = if tab.preview && name.len() + 9 <= MAX_LABEL_BYTES { format!("{name}, preview") } else { name.to_owned() };
    let row = LayoutSpec {
        axis: Axis::Row,
        w: Size::Fixed(wide),
        h: Size::Fill,
        gap,
        pad: [left, 0.0, right, 0.0],
        cross: Align::Center,
        ..LayoutSpec::default()
    };
    let node = Node::new(&own, Role::Tab).label(&name).actions(&[Offers::Click, Offers::Focus]);
    let node = node.flags(|flags| flags.selected = active).seam(kumihimo_ui::display::Side::Right).layout(row);
    b.begin(node.paint(Paint::Surface { kind: StyleKind::Tab, radius }));
    let weight = if active { ACTIVE_WEIGHT } else { 0 };
    let color = tab.preview.then_some(ColorToken::TextTertiary);
    let text = Paint::Label { text: shown.into(), token: TextToken::Tab, weight, color, align: Align::Start, ellipsis: false };
    b.leaf(Node::deco().paint(text).size(Size::Fill, Size::Fill));
    if tab.unsaved {
        let round = Paint::Round { fill: Some(ColorToken::TextSecondary), radius: dot / 2.0, border: None };
        b.leaf(Node::deco().paint(round).size(Size::Fixed(dot), Size::Fixed(dot)));
    }
    let (id, label, sign) = if tab.pinned { ("unpin", "Unpin", "pin") } else { ("close", "Close document", "close") };
    let sign = icons::ui(sign).unwrap_or(IconId(0));
    ghost_icon_button(b, &format!("{own}.{id}"), label, sign, button, button, icon, None);
    b.end();
}

/// The tabs from `first` on that fit in `room`; at least one.
fn fitting(widths: &[f32], first: usize, room: f32) -> Range<usize> {
    let mut used = 0.0;
    let fit = widths[first..].iter().take_while(|width| {
        used += **width;
        used <= room
    });
    first..first + fit.count().max(1)
}

impl Tabs {
    /// The files that are open now, in their order, which of them are pinned or a preview, and the one in front.
    pub fn take(&mut self, files: &[FileInfo], pinned: &[FileId], preview: Option<FileId>, front: Option<FileId>) {
        let tabs = named(files, pinned, preview);
        if self.tabs != tabs || self.front != front {
            self.reveal |= self.front != front || self.tabs.len() != tabs.len();
            (self.tabs, self.front) = (tabs, front);
            self.revision += 1;
        }
    }

    pub fn draw(&mut self, area: Rect, frame: &mut PartFrame<'_>) {
        self.area = area;
        if self.tabs.is_empty() || area.w() <= 0.0 {
            self.area = Rect::default();
            self.tip_is_shown = false;
            return;
        }
        let metric = |token| frame.design.metric(token);
        let around = metric(M::ComponentDocTabPadL) + metric(M::ComponentDocTabPadR) + metric(M::ComponentDocTabClose) + metric(M::SpacingS3);
        let dot = metric(M::ComponentDocTabDot) + metric(M::SpacingS3);
        let mut names = Vec::with_capacity(self.tabs.len());
        let mut widths = Vec::with_capacity(self.tabs.len());
        for tab in &self.tabs {
            let weight = if self.front == Some(tab.id) { ACTIVE_WEIGHT } else { 0 };
            let name = frame.text.ellipsize_middle(&tab.name, TextToken::Tab, weight, WIDEST_NAME);
            let wide = frame.text.measure(&name, TextToken::Tab, weight).ceil() + 1.0;
            widths.push(wide + around + if tab.unsaved { dot } else { 0.0 });
            names.push(name);
        }
        let all_fit = widths.iter().sum::<f32>() <= area.w();
        let room = if all_fit { area.w() } else { (area.w() - 2.0 * ARROW).max(1.0) };
        // A tab that is wider than the room keeps the place for its sign; its name gets what is left.
        for (at, tab) in self.tabs.iter().enumerate().filter(|(at, _)| widths[*at] > room) {
            let weight = if self.front == Some(tab.id) { ACTIVE_WEIGHT } else { 0 };
            let left = room - around - if tab.unsaved { dot } else { 0.0 };
            // Three dots need a few pixels themselves.
            let fits = left >= frame.text.measure("\u{2026}", TextToken::Tab, weight);
            names[at] = if fits { frame.text.ellipsize(&tab.name, TextToken::Tab, weight, left) } else { String::new() };
        }
        let before = self.first;
        self.first = if all_fit { 0 } else { self.first.min(self.tabs.len() - 1) };
        // No empty place at the end while there are tabs before the first.
        while self.first > 0 && widths[self.first - 1..].iter().sum::<f32>() <= room {
            self.first -= 1;
        }
        let front = self.tabs.iter().position(|tab| self.front == Some(tab.id));
        if let Some(front) = front.filter(|_| std::mem::take(&mut self.reveal)) {
            self.first = self.first.min(front);
            while !fitting(&widths, self.first, room).contains(&front) {
                self.first += 1;
            }
        }
        if self.first != before {
            self.revision += 1;
        }
        let shown = fitting(&widths, self.first, room);
        let mut edge = area.x0 + if all_fit { 0.0 } else { ARROW };
        self.edges = vec![edge];
        for wide in &widths[shown.clone()] {
            edge += wide.min(room);
            self.edges.push(edge);
        }
        let icon = |name| icons::ui(name).unwrap_or(IconId(0));
        let (tabs, active, first) = (&self.tabs, self.front, self.first);
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &self.interaction,
            viewport: area,
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let high = area.h();
        let small = frame.design.metric(M::ComponentIconMicro);
        let built = self.panel.update_with(inputs, frame.text, |b| {
            let strip = LayoutSpec { axis: Axis::Row, w: Size::Fixed(area.w()), h: Size::Fixed(high), ..LayoutSpec::default() };
            let list = Node::new("text.tabs", Role::TabList).label("Open files").layout(strip);
            b.begin(list.paint(Paint::Fill(ColorToken::SurfaceStrip)).flags(|flags| flags.clip = true));
            if !all_fit {
                let why = (first == 0).then_some("This is the first tab.");
                ghost_icon_button(b, "text.tabs.before", "Tabs before these", icon("chev_left"), ARROW, high, small, why);
            }
            for at in shown.clone() {
                let (tab, own) = (&tabs[at], author(tabs[at].id));
                let close = format!("{own}.close");
                let wide = widths[at].min(room);
                if tab.pinned || tab.preview {
                    other_tab(b, tab, &names[at], wide, active == Some(tab.id));
                    continue;
                }
                document_tab(b, &own, &tab.name, &names[at], wide, active == Some(tab.id), tab.unsaved, (&close, icon("close")), None);
            }
            if !all_fit {
                let why = (shown.end == tabs.len()).then_some("This is the last tab.");
                ghost_icon_button(b, "text.tabs.after", "Tabs after these", icon("chev_right"), ARROW, high, small, why);
            }
            b.end();
        });
        // Only an id that is used twice is refused; then the last good drawing stays.
        debug_assert!(built.is_ok(), "{built:?}");
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
        self.names = names;
    }

    /// The whole name of the tab on which the pointer rests, when the tab shows only a part of it. Call it after
    /// everything under the tabs was drawn.
    pub fn draw_tip(&mut self, frame: &mut PartFrame<'_>) {
        self.tip_is_shown = false;
        let Some((over, since)) = self.over.filter(|_| self.area.w() > 0.0) else { return };
        let Some(at) = self.tabs.iter().position(|tab| tab.id == over) else { return };
        let name = &self.tabs[at].name;
        if self.names.get(at) == Some(name) {
            return;
        }
        let rested = since.elapsed();
        if rested < REST {
            let after = REST - rested;
            frame.again = Some(frame.again.map_or(after, |again| again.min(after)));
            return;
        }
        let metric = |token| frame.design.metric(token);
        let (pad, gap) = (metric(M::ComponentTipPadX), metric(M::SpacingS2));
        let (line, radius) = (frame.design.text_style(TextToken::Body).line, metric(M::RadiusR3Popup));
        // In a narrow side the name takes several lines.
        let room = (self.area.w() - 2.0 * pad).max(1.0);
        let mut lines = vec![String::new()];
        let mut wide = 0.0_f32;
        for letter in name.chars() {
            let last = lines.last().cloned().unwrap_or_default();
            let longer = format!("{last}{letter}");
            let measured = frame.text.measure(&longer, TextToken::Body, 0);
            if measured > room && !last.is_empty() {
                lines.push(letter.to_string());
            } else {
                wide = wide.max(measured);
                lines.pop();
                lines.push(longer);
            }
        }
        let (w, h) = ((wide.ceil() + 1.0 + 2.0 * pad).min(self.area.w()), lines.len() as f32 * line + 2.0 * gap);
        let edge = at.checked_sub(self.first).and_then(|at| self.edges.get(at)).copied().unwrap_or(self.area.x0);
        let x = edge.min(self.area.x1 - w).max(self.area.x0);
        let ui = Interaction::default();
        // The name, the place and the width make it another picture.
        self.revision += 1;
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &ui,
            viewport: Rect::xywh(x, self.area.y1 + gap, w, h),
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let built = self.tip.update_with(inputs, frame.text, |b| {
            let column = LayoutSpec { axis: Axis::Column, w: Size::Fixed(w), h: Size::Fixed(h), pad: [pad, gap, pad, gap], ..LayoutSpec::default() };
            let face = Paint::Round { fill: Some(ColorToken::SurfaceRaised), radius, border: Some(ColorToken::EdgeSubtle) };
            let label: String = name.chars().take(MAX_LABEL_BYTES / 4).collect();
            b.begin(Node::new("text.tabs.name", Role::Tooltip).label(&label).layout(column).paint(face));
            for text in lines {
                let text = Paint::Label { text, token: TextToken::Body, weight: 0, color: Some(ColorToken::TextPrimary), align: Align::Start, ellipsis: false };
                b.leaf(Node::deco().paint(text).size(Size::Fill, Size::Fixed(line)));
            }
            b.end();
        });
        debug_assert!(built.is_ok(), "{built:?}");
        frame.list.items.extend_from_slice(&self.tip.display_list().items);
        self.tip_is_shown = true;
    }

    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at)
    }

    pub fn height(&self) -> f32 {
        self.area.h()
    }

    /// The tab that the pointer takes along.
    pub fn dragged(&self) -> Option<FileId> {
        self.dragged
    }

    /// The number of the tab that one dropped at `x` comes before, and where that is.
    pub fn gap_at(&self, x: f32) -> (usize, f32) {
        let middles = self.edges.windows(2).map(|edges| (edges[0] + edges[1]) / 2.0);
        let gap = middles.take_while(|middle| *middle < x).count();
        (self.first + gap, self.edges.get(gap).copied().unwrap_or(self.area.x0))
    }

    /// The tab that was pressed stays where it is.
    pub fn let_go(&mut self) {
        (self.pressed, self.dragged) = (None, None);
        self.interaction = Interaction::default();
    }

    fn act(&mut self, pressed: &str) -> Option<TabAct> {
        match pressed {
            "text.tabs.before" => self.step(false),
            "text.tabs.after" => self.step(true),
            id => {
                return self.tabs.iter().find_map(|tab| {
                    let rest = id.strip_prefix(&author(tab.id))?;
                    match rest {
                        "" => Some(TabAct::Show(tab.id)),
                        ".close" => Some(TabAct::Close(tab.id)),
                        ".unpin" => Some(TabAct::Pin(tab.id)),
                        _ => None,
                    }
                })
            }
        }
        None
    }

    fn step(&mut self, on: bool) {
        self.first = if on { (self.first + 1).min(self.tabs.len().saturating_sub(1)) } else { self.first.saturating_sub(1) };
        self.revision += 1;
    }

    fn under(&self, at: Point) -> Option<FileId> {
        let id = kumihimo_ui::hit::hit_test(self.panel.tree(), at)?;
        let id = &self.panel.tree().get(id).author_id;
        self.tabs.iter().map(|tab| tab.id).find(|tab| {
            id.strip_prefix(&author(*tab)).is_some_and(|rest| matches!(rest, "" | ".close" | ".unpin"))
        })
    }

    /// The pointer and the wheel over the tabs.
    pub fn input(&mut self, input: &PartInput<'_>) -> Option<TabAct> {
        match input {
            PartInput::PointerMoved { at, .. } => {
                self.interaction.pointer_move(self.panel.tree(), *at);
                let over = self.under(*at).filter(|_| self.pressed.is_none());
                if over != self.over.map(|(file, _)| file) {
                    self.over = over.map(|file| (file, Instant::now()));
                }
                let far = |from: Point| (at.x - from.x).abs().max((at.y - from.y).abs()) > DRAG;
                if let Some((file, _)) = self.pressed.filter(|(_, from)| far(*from)) {
                    self.dragged = Some(file);
                }
            }
            PartInput::PointerLeft => self.leave(),
            PartInput::PointerDown { at, button: PointerButton::Primary, clicks, .. } => {
                self.interaction.pointer_down(self.panel.tree(), *at);
                self.pressed = self.under(*at).map(|file| (file, *at));
                self.over = None;
                let twice = self.pressed.filter(|_| *clicks == 2).map(|(file, _)| file);
                return twice.filter(|file| self.tabs.iter().any(|tab| tab.id == *file && tab.preview)).map(TabAct::Keep);
            }
            PartInput::PointerUp { at, button: PointerButton::Primary, .. } => {
                (self.pressed, self.dragged) = (None, None);
                let pressed = self.interaction.pointer_up(self.panel.tree(), *at);
                // The keyboard stays with the text.
                self.interaction.focused = None;
                return self.act(&pressed?);
            }
            PartInput::PointerDown { at, button: PointerButton::Middle, .. } => self.middle = self.under(*at),
            PartInput::PointerUp { at, button: PointerButton::Middle, .. } => {
                let down = self.middle.take();
                let down = down.filter(|down| self.under(*at) == Some(*down))?;
                let is_pinned = self.tabs.iter().any(|tab| tab.id == down && tab.pinned);
                return (!is_pinned).then_some(TabAct::Close(down));
            }
            PartInput::Wheel { x, y, .. } if x + y != 0.0 => self.step(x + y > 0.0),
            _ => {}
        }
        None
    }

    /// The pointer is somewhere else.
    pub fn leave(&mut self) {
        (self.pressed, self.dragged, self.over) = (None, None, None);
        self.interaction.hovered = None;
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        if !self.tabs.is_empty() {
            tree.panel(&self.panel.semantic(DESCRIBED));
        }
        if self.tip_is_shown {
            tree.panel(&self.tip.semantic(DESCRIBED));
        }
    }

    /// What an assistive tool or a model asked; `None` when it was not for the tabs.
    pub fn action(&mut self, action: &PartAction<'_>) -> Option<Option<TabAct>> {
        let tree = self.panel.tree();
        let mut ids = tree.preorder().into_iter().map(|id| &tree.get(id).author_id).filter(|id| !id.is_empty());
        let id = ids.find(|id| action.is_for(id))?.clone();
        Some(if action.action == Action::Click { self.act(&id) } else { None })
    }
}
