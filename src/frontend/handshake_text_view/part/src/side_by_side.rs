//! One or more sides, next to each other in columns and in a column one below the other, each with its own tabs and the file in front of them. Who stands where is kept by
//! the open files; here they are drawn, and each gets what is meant for it.

use std::time::Duration;

use handshake_code_documents::{Direction, OfSide, OpenFiles, SideId, Zone};
use handshake_shell_part::accessibility::accesskit::{self, Action, Node};
use handshake_shell_part::accessibility::{KeyPosition, KeySelection, NodeKey, RequestData, SemanticNode};
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{
    node_key, Closing, CursorShape, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};
use kumihimo_ui::display::{DisplayList, ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::tokens::ColorToken;
use serde_json::Value;

use crate::part::{Shared, TextPart};

/// Commands beside those of one side.
const OWN: [&str; 11] = [
    "split",
    "split_down",
    "focus_above_group",
    "focus_below_group",
    "move_tab_to_next_group",
    "move_tab_to_previous_group",
    "focus_group_1",
    "focus_group_2",
    "focus_group_3",
    "focus_left_group",
    "focus_right_group",
];
/// How close to a line between two sides it is taken, in logical pixels.
const GRAB: f32 = 4.0;
/// The narrowest side that dragging makes.
const NARROWEST: f32 = 80.0;
/// The line above the side with the keyboard.
const MARK: f32 = 2.0;

struct Column {
    id: SideId,
    /// It stands below the one before it.
    below: bool,
    part: TextPart,
    /// Of the width, against the other columns. All sides of a column have the same.
    wide: f32,
    /// Of the height, against the others in the column.
    high: f32,
    area: Rect,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Grip {
    Side(SideId),
    /// The line before the side with this number: above it, or to the left of its column.
    Line(usize),
}

pub(crate) struct SideBySide {
    files: OpenFiles,
    shared: Shared,
    waker: Option<PartWaker>,
    runs: Vec<&'static str>,
    columns: Vec<Column>,
    /// Where the person works.
    at: usize,
    has_keyboard: bool,
    /// The side that was told that it has the keyboard.
    told: Option<SideId>,
    /// What the pointer went down in gets it until it goes up.
    held: Option<Grip>,
    over: Option<SideId>,
    /// Where the tab that the pointer takes along would go, and what shows that.
    target: Option<(SideId, Zone, Rect)>,
}

fn author(at: usize) -> String {
    format!("text.side-{}", at + 1)
}

/// Keeps the keys of a side apart from those of the others. Those of the first stay as they are.
fn salt(at: usize) -> u64 {
    if at == 0 { 0 } else { node_key(&author(at)).0 }
}

fn salted(selection: KeySelection, salt: u64) -> KeySelection {
    let own = |place: KeyPosition| KeyPosition { node: NodeKey(place.node.0 ^ salt), ..place };
    KeySelection { anchor: own(selection.anchor), focus: own(selection.focus) }
}

/// The same input in the place of a side whose top left is at `corner`.
fn inside<'a>(input: &PartInput<'a>, corner: Point) -> Option<PartInput<'a>> {
    let own = |at: Point| Point::new(at.x - corner.x, at.y - corner.y);
    Some(match *input {
        PartInput::PointerDown { at, button, clicks, mods } => PartInput::PointerDown { at: own(at), button, clicks, mods },
        PartInput::PointerUp { at, button, mods } => PartInput::PointerUp { at: own(at), button, mods },
        PartInput::PointerMoved { at, mods } => PartInput::PointerMoved { at: own(at), mods },
        PartInput::Wheel { at, x, y, mods } => PartInput::Wheel { at: own(at), x, y, mods },
        PartInput::Files { at, paths } => PartInput::Files { at: own(at), paths },
        _ => return None,
    })
}

impl SideBySide {
    pub fn new(files: OpenFiles, shared: Shared) -> Self {
        let mut runs = TextPart::commands();
        runs.extend(OWN);
        let mut this = Self {
            files,
            shared,
            waker: None,
            runs,
            columns: Vec::new(),
            at: 0,
            has_keyboard: false,
            told: None,
            held: None,
            over: None,
            target: None,
        };
        this.follow();
        this
    }

    /// Takes over which sides there are, and where the person works.
    fn follow(&mut self) {
        let ids = self.files.sides();
        if !self.columns.iter().map(|column| (column.id, column.below)).eq(ids.iter().copied()) {
            let mut before = std::mem::take(&mut self.columns);
            // A new one is as large as the others are in the middle.
            let middle = |share: fn(&Column) -> f32| match before.len() {
                0 => 1.0,
                many => before.iter().map(share).sum::<f32>() / many as f32,
            };
            let (wide, high) = (middle(|column| column.wide), middle(|column| column.high));
            for (id, below) in ids {
                let mut column = match before.iter().position(|column| column.id == id) {
                    Some(at) => before.swap_remove(at),
                    None => {
                        let mut part = TextPart::new(OfSide::new(self.files.clone(), id), self.shared.clone());
                        if let Some(waker) = &self.waker {
                            part.started(waker.clone());
                        }
                        Column { id, below, part, wide, high, area: Rect::default() }
                    }
                };
                column.below = below;
                if let Some(above) = self.columns.last().filter(|_| below) {
                    column.wide = above.wide;
                }
                self.columns.push(column);
            }
        }
        let now = self.files.side();
        self.at = self.columns.iter().position(|column| column.id == now).unwrap_or(0);
    }

    fn lay_out(&mut self, area: Rect) {
        let mut columns: Vec<&mut [Column]> = self.columns.chunk_by_mut(|_, next| next.below).collect();
        let all: f32 = columns.iter().map(|column| column[0].wide).sum();
        // A pixel between them for the line.
        let room = (area.w() - (columns.len() - 1) as f32).max(0.0);
        let (mut x, last) = (0.0, columns.len() - 1);
        for (at, column) in columns.iter_mut().enumerate() {
            let right = if at == last { area.x1 } else { (x + room * column[0].wide / all).round() }.max(x);
            let all: f32 = column.iter().map(|side| side.high).sum();
            let room = (area.h() - (column.len() - 1) as f32).max(0.0);
            let (mut y, last) = (0.0, column.len() - 1);
            for (at, side) in column.iter_mut().enumerate() {
                let foot = if at == last { area.y1 } else { (y + room * side.high / all).round() }.max(y);
                side.area = Rect::new(x, y, right, foot);
                y = foot + 1.0;
            }
            x = right + 1.0;
        }
    }

    /// The line before the side with this number, when there is one: between two columns or between two sides of one.
    fn line_before(&self, at: usize) -> Option<Rect> {
        let side = self.columns.get(at).filter(|_| at > 0)?;
        let area = side.area;
        Some(match side.below {
            true => Rect::new(area.x0, area.y0 - 1.0, area.x1, area.y0),
            false => Rect::new(area.x0 - 1.0, 0.0, area.x0, self.columns.last()?.area.y1),
        })
    }

    fn find(&self, id: SideId) -> Option<usize> {
        self.columns.iter().position(|column| column.id == id)
    }

    fn under(&self, at: Point) -> Grip {
        let is_near = |number: &usize| {
            self.line_before(*number).is_some_and(|line| match self.columns[*number].below {
                true => (at.y - line.y0).abs() <= GRAB && at.x >= line.x0 && at.x < line.x1,
                false => (at.x - line.x0).abs() <= GRAB,
            })
        };
        if let Some(line) = (1..self.columns.len()).find(is_near) {
            return Grip::Line(line);
        }
        let side = self.columns.iter().find(|side| at.x < side.area.x1 && at.y < side.area.y1).or(self.columns.last());
        Grip::Side(side.map_or(self.files.side(), |side| side.id))
    }

    fn drag(&mut self, line: usize, at: Point) {
        let Some((first, second)) = line.checked_sub(1).and_then(|before| Some((self.columns.get(before)?, self.columns.get(line)?)))
        else {
            return;
        };
        let (below, one, two) = (second.below, first.area, second.area);
        let (from, to, at) = if below { (one.y0, two.y1, at.y) } else { (one.x0, two.x1, at.x) };
        let most = (to - NARROWEST).max(from + NARROWEST);
        let part = ((at.clamp(from + NARROWEST, most) - from) / (to - from).max(1.0)).clamp(0.05, 0.95);
        if below {
            let both = first.high + second.high;
            (self.columns[line - 1].high, self.columns[line].high) = (both * part, both * (1.0 - part));
        } else {
            let both = first.wide + second.wide;
            for side in &mut self.columns {
                if side.area.x0 == one.x0 {
                    side.wide = both * part;
                } else if side.area.x0 == two.x0 {
                    side.wide = both * (1.0 - part);
                }
            }
        }
    }

    /// Where a tab that is let go here goes, and what shows that.
    fn target_at(&self, from: SideId, at: Point) -> Option<(SideId, Zone, Rect)> {
        let side = self.columns.iter().find(|side| side.area.contains(at))?;
        let area = side.area;
        let own = Point::new(at.x - area.x0, at.y - area.y0);
        if let Some((gap, mark)) = side.part.gap_at(own) {
            let mark = Rect::new(mark.x0 + area.x0, mark.y0 + area.y0, mark.x1 + area.x0, mark.y1 + area.y0);
            return Some((side.id, Zone::At(gap), mark));
        }
        if own.x > area.w() * 0.75 {
            return Some((side.id, Zone::Right, Rect::new(area.x0 + area.w() / 2.0, area.y0, area.x1, area.y1)));
        }
        if own.y > area.h() * 0.75 {
            return Some((side.id, Zone::Below, Rect::new(area.x0, area.y0 + area.h() / 2.0, area.x1, area.y1)));
        }
        (side.id != from).then_some((side.id, Zone::In, area))
    }

    /// Something for one side, with the place of a menu it asks for.
    fn with<R>(
        &mut self,
        at: usize,
        context: &mut PartContext<'_>,
        work: impl FnOnce(&mut TextPart, &mut PartContext<'_>) -> R,
    ) -> R {
        let column = &mut self.columns[at];
        let corner = Point::new(column.area.x0, column.area.y0);
        context.inside(corner, |context| work(&mut column.part, context))
    }

    fn give(&mut self, id: SideId, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let Some(at) = self.find(id) else { return };
        let corner = self.columns[at].area;
        let own = inside(input, Point::new(corner.x0, corner.y0));
        self.with(at, context, |part, context| part.input(own.as_ref().unwrap_or(input), context));
    }

    /// After anything that was done: the side where the person works has the keyboard.
    fn end(&mut self, context: &mut PartContext<'_>) {
        self.follow();
        let now = self.has_keyboard.then(|| self.columns[self.at].id);
        if self.told != now {
            if let Some(before) = std::mem::replace(&mut self.told, now) {
                self.give(before, &PartInput::Focus(false), context);
            }
            if let Some(now) = now {
                self.give(now, &PartInput::Focus(true), context);
            }
        }
    }

    fn go_from(&mut self, to: Direction, context: &mut PartContext<'_>) -> bool {
        let goes = self.files.go_from_side(to);
        if goes {
            context.show("text");
        }
        goes
    }

    fn go_to(&mut self, at: usize, context: &mut PartContext<'_>) -> bool {
        let Some(column) = self.columns.get(at) else { return false };
        self.files.go_to_side(column.id);
        context.show("text");
        true
    }

    /// Takes a tab along. False: none is.
    fn drag_tab(&mut self, input: &PartInput<'_>, at: Point, context: &mut PartContext<'_>) -> bool {
        let Some(Grip::Side(from)) = self.held else { return false };
        let Some(side) = self.find(from).filter(|side| self.columns[*side].part.dragged().is_some()) else { return false };
        match input {
            PartInput::PointerMoved { .. } => {
                self.target = self.target_at(from, at);
                context.redraw();
            }
            PartInput::PointerUp { .. } => {
                let target = self.target.take().map(|(side, zone, _)| (side, zone));
                self.columns[side].part.drop_tab(target);
                self.held = None;
            }
            _ => {}
        }
        true
    }

    fn pointer(&mut self, input: &PartInput<'_>, at: Point, context: &mut PartContext<'_>) {
        if self.drag_tab(input, at, context) {
            return;
        }
        let grip = self.held.unwrap_or_else(|| self.under(at));
        if let PartInput::PointerMoved { .. } = input {
            let side = match grip {
                Grip::Side(side) => Some(side),
                Grip::Line(_) => None,
            };
            if let Some(left) = self.over.filter(|over| Some(*over) != side) {
                self.give(left, &PartInput::PointerLeft, context);
                context.redraw();
            }
            self.over = side;
        }
        match (grip, input) {
            (Grip::Side(side), _) => {
                if let PartInput::PointerDown { .. } | PartInput::Files { .. } = input {
                    self.files.go_to_side(side);
                }
                if let PartInput::PointerDown { .. } = input {
                    self.held = Some(grip);
                }
                self.give(side, input, context);
            }
            (Grip::Line(_), PartInput::PointerDown { .. }) => self.held = Some(grip),
            (Grip::Line(line), PartInput::PointerMoved { .. }) => {
                let below = self.columns.get(line).is_some_and(|side| side.below);
                context.cursor(if below { CursorShape::ResizeRows } else { CursorShape::ResizeColumns });
                if self.held.is_some() {
                    self.drag(line, at);
                    context.redraw();
                }
            }
            _ => {}
        }
        if let PartInput::PointerUp { .. } = input {
            self.held = None;
        }
    }

    /// The nodes of one side as it gives them.
    fn nodes_of(&self, at: usize) -> PartTree {
        let mut own = PartTree::default();
        self.columns[at].part.accessibility(&mut own);
        own
    }
}

impl Part for SideBySide {
    fn id(&self) -> &'static str {
        "text"
    }

    fn title(&self) -> String {
        "Text".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        for column in &mut self.columns {
            column.part.started(waker.clone());
        }
        self.waker = Some(waker.clone());
        self.files.on_change(move || waker.wake());
    }

    fn backend_changed(&mut self, context: &mut PartContext<'_>) {
        for at in 0..self.columns.len() {
            self.with(at, context, |part, context| part.backend_changed(context));
        }
    }

    fn person_left(&mut self) {
        for column in &mut self.columns {
            column.part.person_left();
        }
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        self.follow();
        for at in 0..self.columns.len() {
            self.with(at, context, |part, context| part.woken(context));
        }
        self.end(context);
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.follow();
        let area = frame.area();
        self.lay_out(area);
        let mut again: Option<Duration> = frame.again;
        for (at, column) in self.columns.iter_mut().enumerate() {
            let mut own = DisplayList::default();
            let mut inner = PartFrame {
                size: (column.area.w(), column.area.h()),
                scale: frame.scale,
                design: frame.design,
                text: &mut *frame.text,
                list: &mut own,
                focused: frame.focused && at == self.at,
                motion: frame.motion,
                again: None,
            };
            column.part.draw(&mut inner);
            if let Some(after) = inner.again {
                again = Some(again.map_or(after, |before| before.min(after)));
            }
            frame.list.push(Prim::PushScissor(column.area));
            frame.list.items.extend(own.items.iter().map(|item| item.translated(column.area.x0, column.area.y0)));
            frame.list.push(Prim::PopScissor);
        }
        frame.again = again;
        if self.columns.len() > 1 {
            let color = frame.design.color(ColorToken::EdgeSeam);
            for rect in (1..self.columns.len()).filter_map(|at| self.line_before(at)) {
                frame.list.push(Prim::Rect { rect, color });
            }
            let now = self.columns[self.at].area;
            let color = frame.design.color(ColorToken::AccentBase);
            frame.list.push(Prim::Rect { rect: Rect::new(now.x0, now.y0, now.x1, now.y0 + MARK), color });
        }
        if let Some((_, zone, rect)) = self.target {
            let mut color = frame.design.color(ColorToken::AccentBase);
            if !matches!(zone, Zone::At(_)) {
                color.a = 64;
            }
            frame.list.push(Prim::Rect { rect, color });
        }
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        self.follow();
        let now = self.columns[self.at].id;
        match input {
            PartInput::Focus(on) => {
                self.has_keyboard = *on;
                if !on {
                    self.held = None;
                    self.target = None;
                    self.columns.iter_mut().for_each(|side| side.part.drop_tab(None));
                }
            }
            PartInput::PointerLeft => {
                if let Some(over) = self.over.take() {
                    self.give(over, input, context);
                }
            }
            PartInput::PointerDown { at, .. }
            | PartInput::PointerUp { at, .. }
            | PartInput::PointerMoved { at, .. }
            | PartInput::Wheel { at, .. }
            | PartInput::Files { at, .. } => self.pointer(input, *at, context),
            PartInput::Compose { field, change } => {
                let is_of = |at: &usize| {
                    let text = self.columns[*at].part.text_focus();
                    text.is_some_and(|text| text.field.0 ^ salt(*at) == field.0)
                };
                if let Some(at) = (0..self.columns.len()).find(is_of) {
                    let own = PartInput::Compose { field: NodeKey(field.0 ^ salt(at)), change: change.clone() };
                    self.with(at, context, |part, context| part.input(&own, context));
                }
            }
            _ => self.give(now, input, context),
        }
        self.end(context);
    }

    fn text_focus(&self) -> Option<PartText> {
        let column = self.columns.get(self.at)?;
        let mut text = column.part.text_focus()?;
        text.field = NodeKey(text.field.0 ^ salt(self.at));
        text.caret.viewport.x += f64::from(column.area.x0);
        text.caret.viewport.y += f64::from(column.area.y0);
        Some(text)
    }

    fn accessibility(&self, tree: &mut PartTree) {
        if let [only] = self.columns.as_slice() {
            return only.part.accessibility(tree);
        }
        for (at, column) in self.columns.iter().enumerate() {
            let (own, salt) = (self.nodes_of(at), salt(at));
            let key = |key: NodeKey| NodeKey(key.0 ^ salt);
            let mut node = Node::new(accesskit::Role::Region);
            node.set_label(format!("Side {}", at + 1));
            node.set_author_id(author(at));
            node.add_action(Action::Focus);
            let area = column.area;
            let [x0, y0, x1, y1] = [area.x0, area.y0, area.x1, area.y1].map(f64::from);
            node.set_bounds(accesskit::Rect::new(x0, y0, x1, y1));
            let mut side = SemanticNode::new(node_key(&author(at)), node);
            side.children = own.top.iter().copied().map(key).collect();
            tree.add(None, side);
            if at == self.at {
                tree.focus = own.focus.map(key);
            }
            for mut node in own.nodes {
                node.key = key(node.key);
                node.children.iter_mut().for_each(|child| *child = key(*child));
                node.relations.iter_mut().for_each(|(_, other)| *other = key(*other));
                node.text_selection = node.text_selection.map(|selection| salted(selection, salt));
                if at > 0 {
                    // Every id is there once.
                    if let Some(id) = node.node.author_id().map(|id| id.strip_prefix("text.").unwrap_or(id).to_owned()) {
                        node.node.set_author_id(format!("{}.{id}", author(at)));
                    }
                }
                tree.nodes.push(node);
            }
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        self.follow();
        let count = self.columns.len();
        let side = (0..count).find(|at| count > 1 && action.is_for(&author(*at)));
        let owner = || (0..count).find(|at| self.nodes_of(*at).find(NodeKey(action.node.0 ^ salt(*at))).is_some());
        if let Some(at) = side {
            self.files.go_to_side(self.columns[at].id);
        } else if let Some(at) = owner() {
            self.files.go_to_side(self.columns[at].id);
            let data = action.data.map(|data| match data {
                RequestData::SetTextSelection(selection) => RequestData::SetTextSelection(salted(*selection, salt(at))),
                other => other.clone(),
            });
            let own = PartAction { node: NodeKey(action.node.0 ^ salt(at)), action: action.action, data: data.as_ref() };
            self.with(at, context, |part, context| part.action(&own, context));
        }
        self.end(context);
    }

    fn runs(&self) -> &[&'static str] {
        &self.runs
    }

    fn key_context(&self) -> Context {
        self.columns[self.at].part.key_context()
    }

    fn run(&mut self, command: &'static Command, args: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        self.follow();
        let done = match command.name {
            "split" | "split_down" => self.files.split(command.name == "split_down"),
            "move_tab_to_next_group" => self.files.take_along(true),
            "move_tab_to_previous_group" => self.files.take_along(false),
            "focus_left_group" => self.go_from(Direction::Left, context),
            "focus_right_group" => self.go_from(Direction::Right, context),
            "focus_above_group" => self.go_from(Direction::Above, context),
            "focus_below_group" => self.go_from(Direction::Below, context),
            "close_all_tabs" => {
                for at in (0..self.columns.len()).rev() {
                    self.with(at, context, |part, context| part.run(command, args, context));
                    if self.columns[at].part.is_asking() {
                        // The person sees the question.
                        self.files.go_to_side(self.columns[at].id);
                    }
                }
                true
            }
            name => match name.strip_prefix("focus_group_").and_then(|number| number.parse::<usize>().ok()) {
                // The next number makes a side, as in VS Code.
                Some(number) => self.go_to(number.saturating_sub(1), context) || (number == self.columns.len() + 1 && self.files.split(false)),
                None => self.with(self.at, context, |part, context| part.run(command, args, context)),
            },
        };
        self.end(context);
        done
    }

    fn open(&mut self, target: &OpenTarget, context: &mut PartContext<'_>) -> bool {
        self.follow();
        let done = self.with(self.at, context, |part, context| part.open(target, context));
        self.end(context);
        done
    }

    fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        self.columns.iter().find_map(|column| column.part.image(image))
    }

    fn closing(&mut self) -> Closing {
        self.follow();
        self.columns[self.at].part.closing()
    }
}
