//! The tree as a part of the window: keys, pointer, scrolling and accessibility.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use handshake_code_documents::{Actor, FileInfo, OpenFiles};
use handshake_code_editor_explorer::{Explorer, Keys, Kind, Marks, Move, Row, View};
use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::accessibility::RequestData;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{node_key, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartTree, PartWaker};
use handshake_shell_window::{Origin, PointerButton};
use kumihimo_ui::controls::scroll::{scroll_bar, Scroll, ScrollDrag};
use kumihimo_ui::controls::{Key, Mods};
use kumihimo_ui::design::{Design, MetricToken as M};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::{ColorToken, TextToken};
use kumihimo_ui::tree::{Align, Axis, Interaction, Node, Paint, Panel, PanelInputs, Role};
use serde_json::Value as Json;

use crate::around::Around;
use crate::choose::Choosing;
use crate::draw::{self, Shown};
use crate::lines::{lines, Line};
use crate::signs::Signs;
use crate::PART;

const TREE: &str = "explorer.tree";
const SCROLL: &str = "explorer.scroll";

/// The tree of the opened folders. `files` is the one of the whole window.
pub fn part(files: OpenFiles, signs: Signs) -> Box<dyn Part> {
    let waker: Arc<OnceLock<PartWaker>> = Arc::default();
    let own = Arc::clone(&waker);
    // The explorer is made before the window gives its waker; nothing is read before that.
    let wake = Arc::new(move || {
        if let Some(waker) = own.get() {
            waker.wake();
        }
    });
    Box::new(ExplorerPart {
        files,
        signs,
        seen: None,
        choosing: Choosing::default(),
        waker,
        explorer: Explorer::new(wake, View::default()),
        around: Around::default(),
        marks: Marks::default(),
        lines: Vec::new(),
        open_shown: true,
        at: None,
        panel: Panel::default(),
        interaction: Interaction::default(),
        ids: Vec::new(),
        drag: ScrollDrag::default(),
        offset: 0.0,
        size: (1.0, 1.0),
        row: 1.0,
        lane: 0.0,
        foot: 0.0,
        error: None,
        focused: false,
        revision: 0,
    })
}

struct ExplorerPart {
    files: OpenFiles,
    signs: Signs,
    /// The numbers of the files and of the signs that are shown.
    seen: Option<(u64, u64)>,
    choosing: Choosing,
    waker: Arc<OnceLock<PartWaker>>,
    explorer: Explorer,
    around: Around,
    marks: Marks,
    lines: Vec<Line>,
    open_shown: bool,
    /// The line with the keyboard when it is none of the tree; the tree knows its own.
    at: Option<Line>,
    panel: Panel,
    interaction: Interaction,
    /// The lines that can be pressed, as drawn last.
    ids: Vec<(String, Line)>,
    drag: ScrollDrag,
    offset: f64,
    size: (f32, f32),
    row: f32,
    lane: f32,
    /// The room at the bottom for an error.
    foot: f32,
    error: Option<String>,
    focused: bool,
    revision: u64,
}

impl ExplorerPart {
    /// Takes in what became different since the last drawing.
    fn take_around(&mut self) {
        match self.choosing.take() {
            Ok(None) => {}
            Ok(Some(folder)) => self.error = self.files.open_folder(folder, Actor::Person).err(),
            Err(error) => self.error = Some(error),
        }
        if let Some(problem) = self.files.take_problem() {
            self.error = Some(problem);
        }
        let now = (self.files.revision(), self.signs.number());
        let before = self.seen.replace(now);
        if before == Some(now) {
            return;
        }
        if before.is_none_or(|(_, signs)| signs != now.1) {
            self.explorer.set_view(self.signs.view());
        }
        let around = Around {
            folders: self.files.folders(),
            recent_folders: self.files.recent_folders(),
            open: self.files.files(),
            front: self.files.front(),
        };
        self.explorer.set_roots(&around.folders);
        let (changes, problems) = self.signs.changes_and_problems();
        let changes: Vec<_> = changes.iter().map(AsRef::as_ref).collect();
        let open = around.open.iter().filter_map(|file| Some((file.path.clone()?, file.unsaved)));
        self.marks = Marks::new(&changes, &problems, &open.collect::<Vec<_>>());
        let front = around.front.filter(|_| around.front != self.around.front);
        let front = around.open.iter().find(|file| Some(file.id) == front).and_then(|file| file.path.clone());
        self.around = around;
        if let Some(front) = front {
            self.explorer.reveal(&front);
        }
    }

    fn view_height(&self) -> f32 {
        (self.size.1 - self.foot).max(1.0)
    }

    fn scroll(&self) -> Scroll {
        let view = self.view_height();
        let content = self.lines.len() as f64 * f64::from(self.row);
        Scroll { axis: Axis::Column, content, view: f64::from(view), lane: view, step: f64::from(self.row) }
    }

    fn bar(&self) -> Rect {
        Rect::xywh(self.size.0 - self.lane, 0.0, self.lane, self.view_height())
    }

    fn row_of(&mut self, line: Line) -> Option<Row> {
        let Line::Row(number) = line else { return None };
        self.explorer.rows().get(number).cloned()
    }

    fn line_of(&mut self, path: &Path) -> Option<usize> {
        let number = self.explorer.rows().iter().position(|row| row.path == path && row.kind != Kind::Note)?;
        self.lines.iter().position(|line| *line == Line::Row(number))
    }

    /// The place of the line with the keyboard.
    fn key_line(&mut self) -> Option<usize> {
        if let Some(at) = self.at {
            return self.lines.iter().position(|line| *line == at);
        }
        let focus = self.explorer.focus()?.to_owned();
        self.line_of(&focus)
    }

    fn show_line(&mut self, line: usize) {
        let (top, row, view) = (line as f64 * f64::from(self.row), f64::from(self.row), f64::from(self.view_height()));
        if top < self.offset {
            self.offset = top;
        } else if top + row > self.offset + view {
            self.offset = top + row - view;
        }
    }

    /// A click or Enter on a line.
    fn press(&mut self, line: Line, keys: Keys, context: &mut PartContext<'_>) {
        self.error = None;
        self.at = Some(line);
        match line {
            Line::Row(_) => {
                let Some(row) = self.row_of(line).filter(|row| row.kind != Kind::Note) else { return };
                self.at = None;
                self.explorer.click(&row.path, keys);
                if matches!(row.kind, Kind::File { .. }) && keys == Keys::default() {
                    open(context, row.path);
                }
            }
            Line::Open(file) => match self.around.open.get(file) {
                Some(FileInfo { path: Some(path), .. }) => open(context, path.clone()),
                Some(file) => self.files.set_front(Some(file.id)),
                None => {}
            },
            Line::OpenHead => self.open_shown = !self.open_shown,
            Line::ChooseFolder => self.choose_folder(context.origin),
            Line::Recent(folder) => {
                if let Some(folder) = self.around.recent_folders.get(folder) {
                    self.error = self.files.open_folder(folder.clone(), actor(context.origin)).err();
                }
            }
            Line::FoldersHead | Line::NoFolder => {}
        }
    }

    fn choose_folder(&mut self, origin: Origin) {
        // The dialog takes the keyboard, so a model does not open it.
        self.error = match (actor(origin), self.waker.get()) {
            (Actor::Person, Some(waker)) => self.choosing.start(waker.clone()).err(),
            (Actor::Person, None) => None,
            _ => Some("Only a person can choose a folder.".to_owned()),
        };
    }

    fn key(&mut self, key: Key, mods: Mods, context: &mut PartContext<'_>) {
        if mods.command || mods.alt {
            return;
        }
        let keys = Keys { ctrl: false, shift: mods.shift };
        let page = ((self.view_height() / self.row) as isize - 1).max(1);
        let step = match key {
            Key::Up => Move::Up,
            Key::Down => Move::Down,
            Key::Left => Move::Left,
            Key::Right => Move::Right,
            Key::Home => Move::First,
            Key::End => Move::Last,
            Key::PageUp => Move::By(-page),
            Key::PageDown => Move::By(page),
            Key::Enter => {
                if let Some(line) = self.key_line().and_then(|at| self.lines.get(at).copied()) {
                    self.press(line, Keys::default(), context);
                }
                return;
            }
            Key::Delete => {
                let Some(Line::Open(file)) = self.at else { return };
                if let Some(file) = self.around.open.get(file) {
                    self.error = self.files.close(file.id).err();
                }
                return;
            }
            Key::Escape => return self.error = None,
            _ => return,
        };
        self.step(step, keys);
        self.reveal_key_line();
    }

    /// The lines above the tree and the tree itself are one list for the arrow keys.
    fn step(&mut self, step: Move, keys: Keys) {
        let can_stop = |line: &Line| !matches!(line, Line::FoldersHead | Line::NoFolder);
        let Some(here) = self.key_line() else {
            self.at = self.lines.iter().copied().find(can_stop).filter(|line| !matches!(line, Line::Row(_)));
            if self.at.is_none() {
                self.explorer.step(Move::First, keys);
            }
            return;
        };
        let first_row = self.lines.iter().position(|line| matches!(line, Line::Row(_)));
        let in_tree = matches!(self.lines[here], Line::Row(_));
        if in_tree && !(step == Move::Up && first_row == Some(here)) {
            return self.explorer.step(step, keys);
        }
        if let (Line::OpenHead, Move::Left | Move::Right) = (self.lines[here], step) {
            return self.open_shown = step == Move::Right;
        }
        let to = match step {
            Move::Up => self.lines[..here].iter().rposition(can_stop),
            Move::Down => self.lines[here + 1..].iter().position(can_stop).map(|more| here + 1 + more),
            Move::First => self.lines.iter().position(can_stop),
            Move::Last => self.lines.iter().rposition(can_stop),
            Move::By(rows) => {
                let to = here.saturating_add_signed(rows).min(self.lines.len() - 1);
                self.lines[..=to].iter().rposition(can_stop)
            }
            Move::Left | Move::Right => None,
        };
        match to.map(|to| self.lines[to]) {
            Some(line @ Line::Row(_)) => self.go_to_row(line),
            Some(line) => self.at = Some(line),
            None => {}
        }
    }

    fn go_to_row(&mut self, line: Line) {
        let Some(row) = self.row_of(line) else { return };
        self.at = None;
        self.explorer.step(Move::First, Keys::default());
        let Some(from) = self.explorer.focus().map(Path::to_owned).and_then(|path| self.line_of(&path)) else { return };
        if let Some(to) = self.line_of(&row.path) {
            self.explorer.step(Move::By(to as isize - from as isize), Keys::default());
        }
    }

    fn reveal_key_line(&mut self) {
        self.lines = lines(&mut self.explorer, &self.around, self.open_shown);
        if let Some(at) = self.key_line() {
            self.show_line(at);
        }
        self.interaction.focus_visible = true;
    }

    fn line_with(&self, id: &str) -> Option<Line> {
        self.ids.iter().find(|(own, _)| own == id).map(|(_, line)| *line)
    }

    fn build(&mut self, frame: &mut PartFrame<'_>) {
        self.revision += 1;
        let scroll = self.scroll();
        self.offset = scroll.clamp(self.offset);
        let first = (self.offset / f64::from(self.row)) as usize;
        let many = (self.view_height() / self.row) as usize + 2;
        let view = first.min(self.lines.len())..(first + many).min(self.lines.len());
        let numbers = self.lines[view.clone()].iter().filter_map(|line| match line {
            Line::Row(number) => Some(*number),
            _ => None,
        });
        let all = self.explorer.rows();
        let rows: Vec<(usize, Row)> = numbers.map(|number| (number, all[number].clone())).collect();
        let key_at = self.key_line().filter(|_| frame.focused && self.interaction.focus_visible);
        let (width, height) = (self.size.0, self.view_height());
        let shown = Shown {
            explorer: &self.explorer,
            rows: &rows,
            around: &self.around,
            marks: &self.marks,
            lines: &self.lines,
            above: (self.offset - first as f64 * f64::from(self.row)) as f32,
            view,
            width: (width - self.lane).max(1.0),
            open_shown: self.open_shown,
            key_at,
        };
        let inputs = PanelInputs {
            state_rev: self.revision,
            ui: &self.interaction,
            viewport: frame.area(),
            scale: frame.scale,
            design: frame.design,
            author_ids: None,
        };
        let (mut ids, offset, bar) = (Vec::new(), self.offset, self.bar());
        let (foot, error) = (self.foot, &self.error);
        let built = self.panel.update_with(inputs, frame.text, |b| {
            let area = Rect::xywh(0.0, 0.0, width, height + foot);
            b.begin(Node::deco().paint(Paint::Fill(ColorToken::SurfacePanel)).at(area));
            let tree = Node::new(TREE, Role::Tree).label("Files").flags(|flags| flags.clip = true);
            b.begin(tree.at(Rect::xywh(0.0, 0.0, shown.width, height)));
            draw::lines(b, &shown, &mut ids);
            b.end();
            b.begin(Node::deco().at(bar));
            scroll_bar(b, SCROLL, "Scroll", &scroll, offset);
            b.end();
            if let Some(error) = error {
                let area = Rect::xywh(0.0, height, width, foot);
                let node = Node::new("explorer.message", Role::Status).label(error.as_str());
                b.begin(node.paint(Paint::Fill(ColorToken::StatusErrorBg)).at(area));
                let inside = Rect::xywh(6.0, 0.0, (width - 12.0).max(0.0), foot);
                draw::words(b, error, TextToken::Body, ColorToken::StatusError, Align::Start, inside);
                b.end();
            }
            b.end();
        });
        debug_assert!(built.is_ok(), "{built:?}");
        // After a refusal the last good drawing stays, with its ids.
        if built.is_ok() {
            self.ids = ids;
        }
    }

    fn pointer_down(&mut self, at: Point, design: &Design) {
        let bar = self.bar();
        if bar.contains(at) {
            let scroll = self.scroll();
            if let Some(offset) = self.drag.press(&scroll, design, bar, at, self.offset) {
                self.offset = offset;
            }
            return;
        }
        self.interaction.pointer_down(self.panel.tree(), at);
    }
}

/// Only what the hardware sent counts as the person.
fn actor(origin: Origin) -> Actor {
    match origin {
        Origin::OperatorDevice => Actor::Person,
        _ => Actor::Model,
    }
}

fn open(context: &mut PartContext<'_>, path: PathBuf) {
    context.open(OpenTarget::File { path, line: None, column: None });
}

impl Part for ExplorerPart {
    fn id(&self) -> &'static str {
        PART
    }

    fn title(&self) -> String {
        "Explorer".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        // It is called once.
        let _ = self.waker.set(waker.clone());
        self.signs.started(waker.clone());
        self.files.on_change(move || waker.wake());
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.take_around();
        let now = Instant::now();
        let next = self.explorer.update(now);
        self.size = (frame.size.0.max(1.0), frame.size.1.max(1.0));
        self.row = draw::row_height(frame.design);
        self.lane = frame.design.metric(M::SizeDockScrollLaneW);
        self.foot = if self.error.is_some() { self.row } else { 0.0 };
        self.focused = frame.focused;
        self.lines = lines(&mut self.explorer, &self.around, self.open_shown);
        if let Some(line) = self.explorer.take_scroll_to().and_then(|path| self.line_of(&path)) {
            self.show_line(line);
        }
        self.build(frame);
        // A tree that looks at the disk again and again is only needed with a folder.
        if !self.around.folders.is_empty() {
            frame.again = Some(next.saturating_duration_since(now));
        }
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        match input {
            PartInput::Key { key: Some(key), mods, .. } => self.key(*key, *mods, context),
            PartInput::PointerMoved { at, .. } => {
                if self.drag.dragging() {
                    let (scroll, bar) = (self.scroll(), self.bar());
                    if let Some(offset) = self.drag.drag(&scroll, context.design, bar, *at, self.offset) {
                        self.offset = offset;
                        context.redraw();
                    }
                } else if self.interaction.pointer_move(self.panel.tree(), *at) {
                    context.redraw();
                }
            }
            PartInput::PointerLeft => {
                if self.interaction.hovered.take().is_some() {
                    context.redraw();
                }
            }
            PartInput::PointerDown { at, button: PointerButton::Primary, .. } => self.pointer_down(*at, context.design),
            PartInput::PointerUp { at, button: PointerButton::Primary, mods } => {
                self.drag.end();
                let pressed = self.interaction.pointer_up(self.panel.tree(), *at);
                if let Some(line) = pressed.and_then(|id| self.line_with(&id)) {
                    self.press(line, Keys { ctrl: mods.command, shift: mods.shift }, context);
                }
            }
            PartInput::Wheel { y, .. } => self.offset = self.scroll().clamp(self.offset + f64::from(*y)),
            PartInput::Focus(false) => {
                self.drag.end();
                self.interaction.pressed = None;
            }
            _ => {}
        }
    }

    fn runs(&self) -> &[&'static str] {
        &["show_explorer", "open_folder", "close_folder"]
    }

    fn key_context(&self) -> Context {
        Context::of(&["listFocus", "filesExplorerFocus"])
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Json>, context: &mut PartContext<'_>) -> bool {
        match command.name {
            "show_explorer" => context.show(PART),
            "open_folder" => self.choose_folder(context.origin),
            "close_folder" => {
                let closed = self.files.folders().into_iter().map(|folder| self.files.remove_folder(&folder, actor(context.origin)));
                self.error = closed.filter_map(Result::err).last();
            }
            _ => return false,
        }
        true
    }

    fn accessibility(&self, tree: &mut PartTree) {
        tree.panel(&self.panel.semantic(10_000));
        for (id, line) in &self.ids {
            let Some(node) = tree.find(node_key(id)) else { continue };
            let open = match line {
                Line::OpenHead => Some(self.open_shown),
                _ => self.panel.tree().find(id).and_then(|drawn| {
                    let actions = &self.panel.tree().get(drawn).actions;
                    let has = |action| actions.contains(&action);
                    if has(kumihimo_ui::tree::Action::Collapse) {
                        Some(true)
                    } else {
                        has(kumihimo_ui::tree::Action::Expand).then_some(false)
                    }
                }),
            };
            if let Some(open) = open {
                node.node.set_expanded(open);
            }
        }
        if self.focused {
            tree.focus = Some(node_key(TREE));
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        if action.is_for(SCROLL) {
            let scroll = self.scroll();
            let to = match (action.action, action.data) {
                (Action::SetValue, Some(RequestData::NumericValue(offset))) => Some(*offset),
                (Action::Increment, _) => scroll.key(self.offset, Key::PageDown),
                (Action::Decrement, _) => scroll.key(self.offset, Key::PageUp),
                _ => None,
            };
            self.offset = scroll.clamp(to.unwrap_or(self.offset));
            return;
        }
        let Some(line) = self.ids.iter().find(|(id, _)| action.is_for(id)).map(|(_, line)| *line) else { return };
        match action.action {
            Action::Click => self.press(line, Keys::default(), context),
            Action::Expand | Action::Collapse => match self.row_of(line) {
                Some(row) if matches!(row.kind, Kind::File { .. }) => self.explorer.toggle_nested(&row.path),
                Some(row) => self.explorer.toggle(&row.path),
                None if line == Line::OpenHead => self.open_shown = !self.open_shown,
                None => {}
            },
            Action::Focus => match line {
                Line::Row(_) => self.go_to_row(line),
                _ => self.at = Some(line),
            },
            _ => {}
        }
    }
}
