//! A tab for each open file, above the text. Tabs that do not fit are reached with the wheel and the two arrows.

use std::ops::Range;

use handshake_code_documents::{FileId, FileInfo};
use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::{PartAction, PartFrame, PartInput, PartTree};
use handshake_shell_window::PointerButton;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::display::IconId;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::icons;
use kumihimo_ui::tokens::{ColorToken, TextToken};
use kumihimo_ui::tree::{Axis, Interaction, LayoutSpec, Node, Paint, Panel, PanelInputs, Role, Size};
use kumihimo_ui::widgets::{document_tab, ghost_icon_button};

/// The widest a name is drawn; a longer one is shortened in the middle.
const WIDEST_NAME: f32 = 200.0;
const ARROW: f32 = 24.0;
/// How many nodes assistive tools are given.
const DESCRIBED: usize = 2048;
const ACTIVE_WEIGHT: u16 = 600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabAct {
    Show(FileId),
    Close(FileId),
}

#[derive(Clone, PartialEq)]
struct Tab {
    id: FileId,
    /// With the folder, when two open files have the same name.
    name: String,
    unsaved: bool,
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
}

fn author(id: FileId) -> String {
    format!("text.tab-{}", id.number())
}

/// The names as they are told apart.
fn named(files: &[FileInfo]) -> Vec<Tab> {
    let twice = |file: &FileInfo| files.iter().any(|other| other.id != file.id && other.name == file.name);
    let folder = |file: &FileInfo| Some(file.path.as_ref()?.parent()?.file_name()?.to_string_lossy().into_owned());
    files
        .iter()
        .map(|file| {
            let name = match folder(file).filter(|_| twice(file)) {
                Some(folder) => format!("{} ({folder})", file.name),
                None => file.name.clone(),
            };
            Tab { id: file.id, name, unsaved: file.unsaved }
        })
        .collect()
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
    /// The files that are open now, in their order, and the one in front.
    pub fn take(&mut self, files: &[FileInfo], front: Option<FileId>) {
        let tabs = named(files);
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
    }

    pub fn contains(&self, at: Point) -> bool {
        self.area.contains(at)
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
            id.strip_prefix(&author(*tab)).is_some_and(|rest| matches!(rest, "" | ".close"))
        })
    }

    /// The pointer and the wheel over the tabs.
    pub fn input(&mut self, input: &PartInput<'_>) -> Option<TabAct> {
        match input {
            PartInput::PointerMoved { at, .. } => {
                self.interaction.pointer_move(self.panel.tree(), *at);
            }
            PartInput::PointerLeft => self.leave(),
            PartInput::PointerDown { at, button: PointerButton::Primary, .. } => {
                self.interaction.pointer_down(self.panel.tree(), *at);
            }
            PartInput::PointerUp { at, button: PointerButton::Primary, .. } => {
                let pressed = self.interaction.pointer_up(self.panel.tree(), *at);
                // The keyboard stays with the text.
                self.interaction.focused = None;
                return self.act(&pressed?);
            }
            PartInput::PointerDown { at, button: PointerButton::Middle, .. } => self.middle = self.under(*at),
            PartInput::PointerUp { at, button: PointerButton::Middle, .. } => {
                let down = self.middle.take();
                return down.filter(|down| self.under(*at) == Some(*down)).map(TabAct::Close);
            }
            PartInput::Wheel { x, y, .. } if x + y != 0.0 => self.step(x + y > 0.0),
            _ => {}
        }
        None
    }

    /// The pointer is somewhere else.
    pub fn leave(&mut self) {
        self.interaction.hovered = None;
    }

    pub fn accessibility(&self, tree: &mut PartTree) {
        if !self.tabs.is_empty() {
            tree.panel(&self.panel.semantic(DESCRIBED));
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
