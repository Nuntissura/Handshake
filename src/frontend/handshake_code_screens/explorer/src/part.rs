//! The tree as a part of the window: what it holds, drawing and accessibility.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use handshake_code_documents::{Actor, OpenFiles};
use handshake_code_editor_explorer::{Edit, Explorer, Keys, Kind, Marks, OpenOrder, Place, Row, View};
use handshake_shell_part::accessibility::accesskit::Action;
use handshake_shell_part::accessibility::RequestData;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{
    node_key, ClipboardFiles, CursorShape, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree,
    PartWaker,
};
use handshake_shell_window::{Origin, PointerButton};
use kumihimo_ui::controls::scroll::{scroll_bar, Scroll, ScrollDrag};
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::geom::Rect;
use kumihimo_ui::tokens::ColorToken;
use kumihimo_ui::tree::{Axis, Interaction, Node, Paint, Panel, PanelInputs, Role};
use serde_json::Value as Json;

use crate::around::Around;
use crate::choose::Choosing;
use crate::commands::RUNS;
use crate::draw::{self, Shown};
use crate::field::Field;
use crate::foot::{Foot, Question, MESSAGE, NO, YES};
use crate::input::Dragged;
use crate::lines::{lines, Line};
use crate::signs::{Places, Signs};
use crate::PART;

const TREE: &str = "explorer.tree";
const SCROLL: &str = "explorer.scroll";
/// Around the filter.
const GAP: f32 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Typing {
    Filter,
    Name,
}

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
        beside: false,
        waker,
        explorer: Explorer::new(wake, View::default()),
        places: Vec::new(),
        held: None,
        to_compare: None,
        around: Around::default(),
        marks: Marks::default(),
        lines: Vec::new(),
        open_shown: true,
        at: None,
        filter: Field::new("explorer.filter", "Filter files by name", "Filter files", ""),
        name: None,
        proposed: String::new(),
        typing: None,
        reveal_name: false,
        question: None,
        error: None,
        panel: Panel::default(),
        interaction: Interaction::default(),
        ids: Vec::new(),
        drag: ScrollDrag::default(),
        dragged: None,
        looks: false,
        offset: 0.0,
        size: (1.0, 1.0),
        row: 1.0,
        lane: 0.0,
        head: 0.0,
        foot: 0.0,
        caret: None,
        focused: false,
        revision: 0,
    })
}

pub(crate) struct ExplorerPart {
    pub files: OpenFiles,
    signs: Signs,
    /// The numbers of the files and of the signs that are shown.
    seen: Option<(u64, u64)>,
    pub choosing: Choosing,
    /// The folder that is being chosen is opened beside the others.
    pub beside: bool,
    pub waker: Arc<OnceLock<PartWaker>>,
    pub explorer: Explorer,
    places: Places,
    /// What was copied or cut in a place. Its files are not on the disk, so they cannot go to the clipboard of Windows.
    pub held: Option<ClipboardFiles>,
    /// The file that another one will be compared with.
    pub to_compare: Option<PathBuf>,
    pub around: Around,
    marks: Marks,
    pub lines: Vec<Line>,
    pub open_shown: bool,
    /// The line with the keyboard when it is none of the tree; the tree knows its own.
    pub at: Option<Line>,
    pub filter: Option<Field>,
    /// For a new file or folder, or another name.
    pub name: Option<Field>,
    /// The name that the field for something new began with.
    pub proposed: String,
    pub typing: Option<Typing>,
    /// The field for the name has to come into view.
    pub reveal_name: bool,
    pub question: Option<Question>,
    pub error: Option<String>,
    pub panel: Panel,
    pub interaction: Interaction,
    /// The lines that can be pressed, as drawn last.
    ids: Vec<(String, Line)>,
    pub drag: ScrollDrag,
    pub dragged: Option<Dragged>,
    /// The press that goes on now is one click, so a file opens only to look at it.
    pub looks: bool,
    pub offset: f64,
    pub size: (f32, f32),
    pub row: f32,
    pub lane: f32,
    /// The room above the list, and under it.
    pub head: f32,
    foot: f32,
    caret: Option<PartText>,
    pub focused: bool,
    revision: u64,
}

impl ExplorerPart {
    /// Their paths in the tree.
    fn files_of(&self, what: &[OpenTarget]) -> Vec<PathBuf> {
        let file = |target: &OpenTarget| match target {
            OpenTarget::File { path, .. } => Some(path.clone()),
            OpenTarget::Record { kind, id } => self.explorer.path_of_record(kind, id),
            _ => None,
        };
        what.iter().filter_map(file).collect()
    }

    /// Takes in what became different since the last drawing.
    fn take_around(&mut self) {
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
            self.explorer.set_choices(self.signs.choices());
            self.take_places();
        }
        let mut open = self.files.files();
        match self.explorer.choices().open_order {
            OpenOrder::Tabs => {}
            OpenOrder::Name => open.sort_by_cached_key(|file| file.name.to_lowercase()),
            OpenOrder::Path => open.sort_by_cached_key(|file| file.path.as_ref().map(|path| path.to_string_lossy().to_lowercase())),
        }
        let around = Around {
            folders: self.files.folders(),
            recent_folders: self.files.recent_folders(),
            open,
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
        if let Some(front) = front.filter(|_| self.signs.choices().follows_front) {
            self.explorer.reveal(&front);
        }
        if let Some((kind, id)) = self.signs.take_record() {
            self.explorer.reveal_record(&kind, &id);
        }
    }

    /// A place that stays keeps what is open in it.
    fn take_places(&mut self) {
        let places = self.signs.places();
        let has = |places: &Places, (root, place): &(PathBuf, Arc<dyn Place>)| {
            places.iter().any(|(own, known)| own == root && Arc::ptr_eq(known, place))
        };
        for gone in self.places.iter().filter(|place| !has(&places, place)) {
            self.explorer.remove_place(&gone.0);
        }
        for new in places.iter().filter(|place| !has(&self.places, place)) {
            self.explorer.add_place(new.0.clone(), Arc::clone(&new.1));
        }
        self.places = places;
    }

    pub(crate) fn view_height(&self) -> f32 {
        (self.size.1 - self.head - self.foot).max(1.0)
    }

    pub(crate) fn scroll(&self) -> Scroll {
        let view = self.view_height();
        let content = self.lines.len() as f64 * f64::from(self.row);
        Scroll { axis: Axis::Column, content, view: f64::from(view), lane: view, step: f64::from(self.row) }
    }

    pub(crate) fn bar(&self) -> Rect {
        Rect::xywh(self.size.0 - self.lane, self.head, self.lane, self.view_height())
    }

    pub(crate) fn line_with(&self, id: &str) -> Option<Line> {
        self.ids.iter().find(|(own, _)| own == id).map(|(_, line)| *line)
    }

    /// The line on which the name is typed, and how the field stands on it.
    fn name_line(&mut self) -> Option<(usize, usize, bool)> {
        self.name.as_ref()?;
        let renamed = match self.explorer.editing()? {
            Edit::Rename { path } => Some(path.clone()),
            _ => None,
        };
        if let Some(path) = renamed {
            let at = self.line_of(&path)?;
            let row = self.row_of(self.lines[at])?;
            return Some((at, row.depth, matches!(row.kind, Kind::Folder { .. })));
        }
        self.lines.iter().enumerate().find_map(|(at, line)| match line {
            Line::New { depth, folder } => Some((at, *depth, *folder)),
            _ => None,
        })
    }

    fn build(&mut self, frame: &mut PartFrame<'_>, foot: Option<&Foot>) {
        self.revision += 1;
        let name_line = self.name_line();
        if let Some((at, ..)) = name_line.filter(|_| std::mem::take(&mut self.reveal_name)) {
            self.show_line(at);
        }
        let scroll = self.scroll();
        self.offset = scroll.clamp(self.offset);
        let first = (self.offset / f64::from(self.row)) as usize;
        let many = (self.view_height() / self.row) as usize + 2;
        let view = first.min(self.lines.len())..(first + many).min(self.lines.len());
        let (width, height, head) = (self.size.0, self.view_height(), self.head);
        let inner = (width - self.lane).max(1.0);
        let filter_area = Rect::xywh(GAP, GAP, (width - 2.0 * GAP).max(1.0), (head - 2.0 * GAP).max(1.0));
        if let Some(filter) = self.filter.as_mut().filter(|_| head > 0.0) {
            filter.place(filter_area, frame.design, frame.text);
        }
        if let (Some((at, depth, folder)), Some(name)) = (name_line, &mut self.name) {
            let top = head + (at as f64 * f64::from(self.row) - self.offset) as f32;
            let area = draw::name_area(depth, folder, inner, self.row).translate(0.0, top);
            name.place(area, frame.design, frame.text);
        }
        let numbers = self.lines[view.clone()].iter().filter_map(|line| match line {
            Line::Row(number) => Some(*number),
            _ => None,
        });
        let all = self.explorer.rows();
        let rows: Vec<(usize, Row)> = numbers.map(|number| (number, all[number].clone())).collect();
        let in_list = frame.focused && self.typing.is_none() && self.interaction.focus_visible;
        let key_at = self.key_line().filter(|_| in_list);
        let dragged = self.dragged.as_ref().filter(|dragged| dragged.active);
        let shown = Shown {
            explorer: &self.explorer,
            rows: &rows,
            around: &self.around,
            marks: &self.marks,
            lines: &self.lines,
            above: (self.offset - first as f64 * f64::from(self.row)) as f32,
            view,
            width: inner,
            open_shown: self.open_shown,
            key_at,
            name: name_line.and_then(|(at, ..)| Some((at, self.name.as_ref()?))),
            drop_into: dragged.and_then(|dragged| dragged.over.as_ref()).map(|(path, _)| path.as_path()),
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
        let filter = self.filter.as_ref().filter(|_| head > 0.0);
        let filter_focused = frame.focused && self.typing == Some(Typing::Filter);
        let built = self.panel.update_with(inputs, frame.text, |b| {
            let area = Rect::xywh(0.0, 0.0, width, self.size.1);
            b.begin(Node::deco().paint(Paint::Fill(ColorToken::SurfacePanel)).at(area));
            if let Some(filter) = filter {
                filter.draw(b, filter_area, filter_focused);
            }
            let tree = Node::new(TREE, Role::Tree).label("Files").flags(|flags| flags.clip = true);
            b.begin(tree.at(Rect::xywh(0.0, head, inner, height)));
            draw::lines(b, &shown, &mut ids);
            b.end();
            b.begin(Node::deco().at(bar));
            scroll_bar(b, SCROLL, "Scroll", &scroll, offset);
            b.end();
            if let Some(foot) = foot {
                foot.draw(b, Rect::xywh(0.0, head + height, width, foot.height));
            }
            b.end();
        });
        debug_assert!(built.is_ok(), "{built:?}");
        // After a refusal the last good drawing stays, with its ids.
        if built.is_ok() {
            self.ids = ids;
        }
    }
}

/// Only what the hardware sent counts as the person.
pub(crate) fn actor(origin: Origin) -> Actor {
    match origin {
        Origin::OperatorDevice => Actor::Person,
        _ => Actor::Model,
    }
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

    fn person_left(&mut self) {
        self.clear_filter();
        if self.name.is_some() {
            self.cancel_name();
        }
        self.explorer.forget_undo();
        (self.question, self.held, self.to_compare, self.error) = (None, None, None, None);
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        self.explorer.update(Instant::now());
        self.settle(context);
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.take_around();
        let now = Instant::now();
        let next = self.explorer.update(now);
        self.size = (frame.size.0.max(1.0), frame.size.1.max(1.0));
        self.row = draw::row_height(frame.design);
        self.lane = frame.design.metric(M::SizeDockScrollLaneW);
        let has_folder = self.has_tree();
        self.head = if has_folder { frame.design.metric(M::SizeFieldH) + 2.0 * GAP } else { 0.0 };
        let foot = Foot::new(self.question.as_ref(), self.error.as_deref(), self.size.0, frame.design, frame.text);
        self.foot = foot.as_ref().map_or(0.0, |foot| foot.height);
        self.focused = frame.focused;
        let dragging = self.go_on_dragging(now);
        self.lines = lines(&mut self.explorer, &self.around, self.open_shown);
        if self.name.is_some() {
            self.follow_name();
            self.lines = lines(&mut self.explorer, &self.around, self.open_shown);
        }
        if let Some(line) = self.explorer.take_scroll_to().and_then(|path| self.line_of(&path)) {
            self.show_line(line);
        }
        self.build(frame, foot.as_ref());
        self.caret = self.field().and_then(|field| field.place_of_caret(frame.design));
        // A tree that looks at the disk again and again is only needed with a folder.
        let looks = has_folder.then(|| next.saturating_duration_since(now));
        frame.again = dragging.into_iter().chain(looks).min();
        frame.list.items.extend_from_slice(&self.panel.display_list().items);
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        match input {
            PartInput::Key { key: Some(key), mods, .. } => self.key(*key, *mods, context),
            PartInput::Text(text) => self.text(text, context),
            PartInput::Compose { field, change } => {
                let Some(own) = self.field().filter(|own| node_key(own.id) == *field) else { return };
                let outcome = own.edit.compose(change.clone()).unwrap_or_default();
                self.typed(outcome, context);
            }
            PartInput::PointerMoved { at, .. } => self.pointer_moved(*at, context),
            PartInput::PointerLeft => {
                if self.interaction.hovered.take().is_some() {
                    context.redraw();
                }
            }
            PartInput::PointerDown { at, button: PointerButton::Primary, clicks, mods } => {
                self.pointer_down(*at, *clicks, *mods, context);
            }
            PartInput::PointerDown { at, button: PointerButton::Secondary, .. } => self.menu(*at, context),
            PartInput::PointerUp { at, button: PointerButton::Primary, mods } => self.pointer_up(*at, *mods, context),
            PartInput::Wheel { y, .. } => self.offset = self.scroll().clamp(self.offset + f64::from(*y)),
            // Files of this tree that were over another part came back.
            PartInput::Carried { at, what } => {
                if !self.files_of(what).is_empty() && self.folder_at(*at).is_some() {
                    context.cursor(CursorShape::Move);
                }
            }
            PartInput::Dropped { at, what } => {
                if let Some(into) = self.folder_at(*at) {
                    self.dropped(self.files_of(what), into, false, context.origin);
                }
            }
            PartInput::Files { at, paths } => self.files_dropped(*at, paths, context.origin),
            PartInput::Focus(false) => {
                self.drag.end();
                self.dragged = None;
                self.interaction.pressed = None;
            }
            _ => {}
        }
    }

    fn text_focus(&self) -> Option<PartText> {
        self.caret.filter(|_| self.typing.is_some())
    }

    fn runs(&self) -> &[&'static str] {
        RUNS
    }

    fn key_context(&self) -> Context {
        if self.typing.is_some() {
            Context::of(&["inputFocus", "textInputFocus", "filesExplorerFocus"])
        } else if self.question.is_some() {
            // Enter and Escape answer it, and no key does anything to the files under it.
            Context::of(&["filesExplorerFocus"])
        } else {
            Context::of(&["listFocus", "filesExplorerFocus"])
        }
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Json>, context: &mut PartContext<'_>) -> bool {
        if command.name == "explorer_delete" && self.close_open_file() {
            return true;
        }
        self.run_command(command, context)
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
            tree.focus = Some(match self.typing {
                Some(Typing::Filter) => node_key("explorer.filter"),
                Some(Typing::Name) => node_key("explorer.name"),
                None => node_key(TREE),
            });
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
        for (id, typing) in [("explorer.filter", Typing::Filter), ("explorer.name", Typing::Name)] {
            if action.is_for(id) {
                self.typing = Some(typing);
                if let (Action::SetValue, Some(RequestData::Value(value))) = (action.action, action.data) {
                    if let Some(field) = self.field() {
                        let outcome = field.edit.set_text(value);
                        self.typed(outcome, context);
                    }
                }
                return;
            }
        }
        if let Some(id) = [YES, NO, MESSAGE].into_iter().find(|id| action.is_for(id)) {
            if action.action == Action::Click {
                self.press_id(id, Keys::default(), context);
            }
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
            Action::Focus => self.go_to(line),
            _ => {}
        }
    }
}
